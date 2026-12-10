//! The open profile: its store, and for each account with a saved password a worker on a
//! background runtime that keeps the account in step (`engine::watch_inbox`) and downloads the
//! bodies asked for (`engine::fetch_body`), each on a connection and a store connection of its
//! own. The UI reads the store directly and hears about changes as [`MailEvent`]s.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use engine::{
    Account, AccountId, Action, Error, Identities, Identity, ImapSession as _, MessageId, SyncEvent, TlsMode,
    fetch_body, watch_inbox,
};
use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Task};
use imap::Session;
use mail_store::{Key, Store};
use rustls::ClientConfig;
use tokio::runtime::Runtime;
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::profile::Profile;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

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
}

/// A message body, or why it isn't here yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyState {
    Downloaded(Vec<u8>),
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
    Stopped(AccountId, Error),
    Body(MessageId, engine::Result<()>),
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
    accounts: Vec<AccountState>,
    fetches: HashMap<MessageId, Fetch>,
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
            let mut mail = Mail {
                profile,
                store,
                accounts: Vec::new(),
                fetches: HashMap::new(),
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

    #[cfg(any(test, feature = "driver"))]
    pub(crate) fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    pub fn accounts(&self) -> &[AccountState] {
        &self.accounts
    }

    /// Whether a sync or a body download is under way.
    pub fn busy(&self) -> bool {
        self.accounts.iter().any(|state| state.status == Status::Syncing)
            || self.fetches.values().any(|fetch| matches!(fetch, Fetch::Pending))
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
            self.accounts.push(AccountState {
                account,
                status: Status::NoPassword,
                worker: None,
            });
            self.start(self.accounts.len() - 1);
        }
    }

    fn start(&mut self, index: usize) {
        let state = &mut self.accounts[index];
        let Some(password) = self.profile.passwords.get(state.account.id) else {
            state.status = Status::NoPassword;
            return;
        };
        let login = Login::new(&state.account, password, self.profile.tls.clone());
        let wake = Arc::new(Notify::new());
        let (bodies, requests) = unbounded_channel();
        let work = run(
            state.account.id,
            login,
            self.profile.database.clone(),
            self.profile.key.clone(),
            wake.clone(),
            requests,
            self.reports.clone(),
        );
        let task = self.runtime.get_or_insert_with(runtime).spawn(work);
        state.status = Status::Syncing;
        state.worker = Some(Worker { wake, bodies, task });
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

    /// The body of `message`, asking `account`'s worker to download it when it isn't stored.
    pub fn body(&mut self, account: AccountId, message: MessageId) -> BodyState {
        if let Ok(Some(raw)) = self.store.body(message) {
            return BodyState::Downloaded(raw);
        }
        match self.fetches.get(&message) {
            Some(Fetch::Pending) => return BodyState::Fetching,
            Some(Fetch::Offline) => return BodyState::Offline,
            Some(Fetch::Failed(error)) => return BodyState::Failed(error.clone()),
            None => {}
        }
        let online = self
            .accounts
            .iter()
            .find(|state| state.account.id == account)
            .is_some_and(|state| matches!(state.status, Status::Syncing | Status::UpToDate));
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

    fn worker(&self, account: AccountId) -> Option<&Worker> {
        self.accounts
            .iter()
            .find(|state| state.account.id == account)?
            .worker
            .as_ref()
    }

    /// Logs in to check the account, then saves it with its password and starts syncing it.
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
        let check = self
            .runtime
            .get_or_insert_with(runtime)
            .spawn(async move { login.connect().await.map(drop) });
        cx.spawn(async move |this, cx| {
            let checked = check.await.map_err(|error| error.to_string())?;
            checked.map_err(|error| explain(&error, &account))?;
            this.update(cx, |mail, cx| mail.save_account(account, &new.password, cx))
                .map_err(|_| "The window closed.".to_owned())?
        })
    }

    fn next_account_id(&self) -> AccountId {
        let last = self.accounts.iter().map(|state| state.account.id.0).max();
        AccountId(last.unwrap_or(0) + 1)
    }

    fn save_account(
        &mut self,
        account: Account,
        password: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.profile.passwords.set(account.id, password)?;
        self.store
            .save_account(&account)
            .map_err(|error| error.to_string())?;
        self.load_accounts();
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
                        SyncEvent::Failed { .. } | SyncEvent::Refused { .. } => continue,
                    };
                    if status == Status::UpToDate {
                        self.fetches.retain(|_, fetch| !matches!(fetch, Fetch::Offline));
                    }
                    self.set_status(account, status);
                }
                Report::Stopped(account, error) => {
                    changed = true;
                    let status = match error {
                        Error::Auth(_) => Status::LoginRefused,
                        other => Status::Stopped(other.to_string()),
                    };
                    self.set_status(account, status);
                }
                Report::Body(message, result) => {
                    match result {
                        Ok(()) => self.fetches.remove(&message),
                        Err(Error::Network(_)) => self.fetches.insert(message, Fetch::Offline),
                        Err(error) => self.fetches.insert(message, Fetch::Failed(error.to_string())),
                    };
                    cx.emit(MailEvent::Body(message));
                }
            }
        }
        if changed {
            cx.emit(MailEvent::Changed);
        }
        cx.notify();
    }

    fn set_status(&mut self, account: AccountId, status: Status) {
        if let Some(state) = self.accounts.iter_mut().find(|state| state.account.id == account) {
            state.status = status;
        }
    }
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
        tokio::time::timeout(CONNECT_TIMEOUT, connecting)
            .await
            .unwrap_or_else(|_| Err(Error::Network(format!("no answer within {CONNECT_TIMEOUT:?}"))))
    }
}

async fn run(
    account: AccountId,
    login: Login,
    database: PathBuf,
    key: Key,
    wake: Arc<Notify>,
    requests: UnboundedReceiver<MessageId>,
    reports: UnboundedSender<Report>,
) {
    let sync = async {
        let mut store = match Store::open(&database, &key) {
            Ok(store) => store,
            Err(error) => {
                drop(reports.send(Report::Stopped(account, error.into())));
                return;
            }
        };
        let error = watch_inbox(
            || login.connect(),
            tokio::time::sleep,
            || wake.notified(),
            &mut store,
            account,
            |event| drop(reports.send(Report::Sync(account, event))),
        )
        .await;
        drop(reports.send(Report::Stopped(account, error)));
    };
    tokio::join!(sync, fetch_bodies(&login, &database, &key, requests, &reports));
}

async fn fetch_bodies(
    login: &Login,
    database: &Path,
    key: &Key,
    mut requests: UnboundedReceiver<MessageId>,
    reports: &UnboundedSender<Report>,
) {
    let mut store = None;
    let mut session = None;
    while let Some(message) = requests.recv().await {
        let result = fetch(login, database, key, &mut store, &mut session, message).await;
        drop(reports.send(Report::Body(message, result)));
    }
}

async fn fetch(
    login: &Login,
    database: &Path,
    key: &Key,
    store: &mut Option<Store>,
    session: &mut Option<Session>,
    message: MessageId,
) -> engine::Result<()> {
    let store = match store {
        Some(store) => store,
        None => store.insert(Store::open(database, key)?),
    };
    let reused = session.is_some();
    let result = fetch_on(login, store, session, message).await;
    // A server may drop a connection that sat idle between downloads.
    if reused && matches!(result, Err(Error::Network(_))) {
        return fetch_on(login, store, session, message).await;
    }
    result
}

async fn fetch_on(
    login: &Login,
    store: &mut Store,
    session: &mut Option<Session>,
    message: MessageId,
) -> engine::Result<()> {
    let mut imap = match session.take() {
        Some(imap) => imap,
        None => login.connect().await?,
    };
    let result = fetch_body(&mut imap, store, message).await.map(drop);
    if !matches!(result, Err(Error::Network(_))) {
        *session = Some(imap);
    }
    result
}

#[cfg(test)]
mod tests {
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
}
