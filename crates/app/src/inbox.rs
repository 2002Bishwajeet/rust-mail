//! The main window: accounts and their mailboxes, the message list with search, and the reader
//! or the compose pane, all read from the local store and refreshed as the sync workers change it
//! (SPEC §3.3–3.6).

use std::time::{Duration, SystemTime};

use engine::{
    AccountId, Action as MailAction, Answer, Flags, MailKey, MailboxId, MailboxRole, MessageId, Messages,
    Query, StoreMode, Uid, UidValidity,
};
use gpui_kit::assets::IconName;
use gpui_kit::base::actions::{Confirm, SelectDown, SelectUp};
use gpui_kit::component::input::{Escape, Input, InputEvent, InputState};
use gpui_kit::component::list::{List, ListEvent, ListState};
use gpui_kit::component::sidebar::{Sidebar, SidebarGroup, SidebarMenu, SidebarMenuItem};
use gpui_kit::component::{ActiveTheme as _, Icon, IndexPath, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement, KeyBinding,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Task, TestSupportExt as _, Window,
    actions, div, prelude::FluentBuilder as _,
};
use jiff::tz::TimeZone;
use mail_store::{Order, Store, StoredMessage, ThreadRow};

use crate::components::{MailboxRow, ToolbarButton};
use crate::compose::{self, Closed, Compose};
use crate::mail::{BodyState, Mail, MailEvent};
use crate::palette::{self, Entry, Run};
use crate::reader::{
    self, Body, LineDown, LineUp, NextInThread, OpenMessage, PageDown, PageUp, PreviousInThread, Reader,
    ReaderEvent, RetryRemoteContent, ThreadEntry, ToggleRemoteContent, ToggleSimplified,
};
use crate::setup::{AccountSetup, SetupEvent};
use crate::theme::{self, StyledText as _, TextRole};
use crate::thread_list::{self, Rows, ThreadList};
use crate::{dates, labels};

actions!(
    inbox,
    [
        /// Moves the selected thread to the account's Archive mailbox.
        Archive,
        /// Moves the selected thread to the account's Trash mailbox.
        Delete,
        ToggleFlag,
        ToggleRead,
        FocusSearch,
        OpenPalette,
        AddAccount,
        FocusMessageList,
        NewMessage,
        Reply,
        ReplyAll,
        Forward
    ]
);

const LIST_KEY_CONTEXT: &str = "MessageList";
pub(crate) const WINDOW_KEY_CONTEXT: &str = "Inbox";
/// Single-letter keys must not fire while a text input or the compose pane has focus: gpui-kit's
/// inputs set the "Input" key context.
const TYPING_FREE_CONTEXT: &str = "Inbox && !Input && !Compose";
const PALETTE_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-k"
} else {
    "ctrl-k"
};
const SEARCH_RESULTS: usize = 200;
const MARK_READ_AFTER: Duration = Duration::from_millis(500);

/// Binds the message list's, the reader's and the window's keys.
pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("j", SelectDown, Some(LIST_KEY_CONTEXT)),
        KeyBinding::new("k", SelectUp, Some(LIST_KEY_CONTEXT)),
        KeyBinding::new("i", ToggleRemoteContent, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("shift-i", RetryRemoteContent, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("v", ToggleSimplified, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("n", NextInThread, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("p", PreviousInThread, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("e", Archive, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("#", Delete, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("s", ToggleFlag, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("u", ToggleRead, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("/", FocusSearch, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("c", NewMessage, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("r", Reply, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("a", ReplyAll, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("f", Forward, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new(PALETTE_KEY, OpenPalette, Some(WINDOW_KEY_CONTEXT)),
        KeyBinding::new("escape", FocusMessageList, Some(WINDOW_KEY_CONTEXT)),
        KeyBinding::new("up", LineUp, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("down", LineDown, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("pageup", PageUp, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("shift-space", PageUp, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("pagedown", PageDown, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("space", PageDown, Some(reader::KEY_CONTEXT)),
    ]);
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Listing {
    Nothing,
    Mailbox(MailboxId),
    Search(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MailboxEntry {
    account: AccountId,
    id: MailboxId,
    name: String,
    role: Option<MailboxRole>,
    uid_validity: Option<UidValidity>,
    unread: usize,
}

impl MailboxEntry {
    /// The role's name, whatever the server calls the mailbox ("Sent Items" is "Sent").
    fn label(&self) -> String {
        self.role
            .map_or_else(|| self.name.clone(), |role| role_name(role).to_owned())
    }

    fn icon(&self) -> IconName {
        match self.role {
            Some(MailboxRole::Inbox) => IconName::Inbox,
            Some(MailboxRole::Drafts) => IconName::FilePen,
            Some(MailboxRole::Sent) => IconName::Send,
            Some(MailboxRole::Archive) => IconName::Archive,
            Some(MailboxRole::Junk) => IconName::OctagonAlert,
            Some(MailboxRole::Trash) => IconName::Trash,
            None => IconName::Folder,
        }
    }

    fn order(&self) -> (usize, String) {
        let rank = match self.role {
            Some(MailboxRole::Inbox) => 0,
            Some(MailboxRole::Drafts) => 1,
            Some(MailboxRole::Sent) => 2,
            Some(MailboxRole::Archive) => 3,
            Some(MailboxRole::Junk) => 4,
            Some(MailboxRole::Trash) => 5,
            None => 6,
        };
        (rank, self.name.to_lowercase())
    }
}

/// The main window: mailboxes, the message list and the selected message.
pub struct Inbox {
    mail: Entity<Mail>,
    mailboxes: Vec<MailboxEntry>,
    current: Option<MailboxId>,
    listing: Listing,
    /// No message matched every word of the search, so it lists those with any of them.
    any_word: bool,
    list: Entity<ListState<ThreadList>>,
    reader: Entity<Reader>,
    search: Entity<InputState>,
    setup: Option<Entity<AccountSetup>>,
    zone: TimeZone,
    parsing: Option<((MailKey, MessageId), Task<()>)>,
    /// The message of the selected thread the reader shows. It stays there when newer mail joins
    /// the thread, until the user opens another.
    opened: Option<MessageId>,
    marking_read: Option<Task<()>>,
    /// Shown over the reader while a message is written.
    compose: Option<Entity<Compose>>,
    compose_closed: Option<Subscription>,
    /// Reading the message to answer before the compose pane opens.
    opening: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Inbox {
    pub fn new(mail: Entity<Mail>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let inbox = cx.weak_entity();
        let clear_search = move |window: &mut Window, cx: &mut App| {
            inbox.update(cx, |inbox, cx| inbox.clear_search(window, cx)).ok();
        };
        let list = cx.new(|cx| ListState::new(ThreadList::new(mail.clone(), clear_search), window, cx));
        let reader = cx.new(Reader::new);
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search mail"));
        let subscriptions = vec![
            cx.subscribe_in(&mail, window, Self::on_mail_event),
            cx.subscribe_in(&list, window, Self::on_list_event),
            cx.subscribe_in(&search, window, Self::on_search_event),
            cx.subscribe_in(&reader, window, Self::on_reader_event),
            theme::follow_system_appearance(window, cx),
        ];
        let mut inbox = Self {
            mail,
            mailboxes: Vec::new(),
            current: None,
            listing: Listing::Nothing,
            any_word: false,
            list,
            reader,
            search,
            setup: None,
            zone: TimeZone::system(),
            parsing: None,
            opened: None,
            marking_read: None,
            compose: None,
            compose_closed: None,
            opening: None,
            _subscriptions: subscriptions,
        };
        inbox.reload(window, cx);
        if inbox.setup.is_none() {
            inbox.list.update(cx, |list, cx| list.focus(window, cx));
        }
        inbox
    }

    pub fn mail(&self) -> &Entity<Mail> {
        &self.mail
    }

    pub fn reader(&self) -> &Entity<Reader> {
        &self.reader
    }

    pub fn setup(&self) -> Option<&Entity<AccountSetup>> {
        self.setup.as_ref()
    }

    pub fn compose(&self) -> Option<&Entity<Compose>> {
        self.compose.as_ref()
    }

    /// Row of the selected message, if any.
    pub fn selected_row(&self, cx: &App) -> Option<usize> {
        self.list.read(cx).selected_index().map(|index| index.row)
    }

    /// Rows in the list.
    pub fn row_count(&self, cx: &App) -> usize {
        self.list.read(cx).delegate().len()
    }

    /// Whether nothing is loading or about to change: no sync or download under way, no account
    /// being checked, the shown message parsed and rendered, and not waiting to mark it read.
    pub fn settled(&self, cx: &App) -> bool {
        !self.mail.read(cx).busy()
            && self.parsing.is_none()
            && self.marking_read.is_none()
            && self.opening.is_none()
            && !self.reader.read(cx).rendering()
            && !self.setup.as_ref().is_some_and(|setup| setup.read(cx).checking())
    }

    /// The mailbox the list shows, unless it shows search results.
    pub fn current_mailbox(&self) -> Option<MailboxId> {
        self.current
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mail.read(cx).accounts().is_empty() {
            if self.setup.is_none() {
                self.open_setup(false, window, cx);
            }
            return;
        }
        if self
            .setup
            .as_ref()
            .is_some_and(|setup| !setup.read(cx).cancellable())
        {
            self.setup = None;
            self.list.update(cx, |list, cx| list.focus(window, cx));
        }
        self.mailboxes = mailboxes(self.mail.read(cx));
        let current_exists = self
            .current
            .is_some_and(|current| self.mailboxes.iter().any(|mailbox| mailbox.id == current));
        if !current_exists {
            self.current = self
                .mailboxes
                .iter()
                .find(|mailbox| mailbox.role == Some(MailboxRole::Inbox))
                .or(self.mailboxes.first())
                .map(|mailbox| mailbox.id);
        }
        self.refresh(window, cx);
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.search.read(cx).value();
        let query = Query::parse(&text);
        let listing = match self.current {
            _ if !query.is_empty() => Listing::Search(text.trim().to_owned()),
            Some(mailbox) => Listing::Mailbox(mailbox),
            None => Listing::Nothing,
        };
        let viewing = match listing {
            Listing::Mailbox(mailbox) => Some(mailbox),
            Listing::Search(_) | Listing::Nothing => None,
        };
        crate::desktop::set_viewing(viewing, cx);
        let unchanged = self.listing == listing;
        let new_search = !unchanged && matches!(listing, Listing::Search(_));
        let store = self.mail.read(cx).store();
        let mut any_word = false;
        let rows = match listing {
            Listing::Search(_) => {
                let found = store
                    .search(&query, Order::Relevance, SEARCH_RESULTS)
                    .unwrap_or_default();
                let any_word_ended = self.any_word && !found.any_word;
                any_word = found.any_word;
                let mut rows = found.messages.into_iter().map(thread_list::found).collect();
                if unchanged && !any_word_ended {
                    let list = self.list.read(cx);
                    let listed = list.delegate().found_rows();
                    let down_to_selected = list.selected_index().map_or(0, |index| index.row + 1);
                    keep_listed(store, &mut rows, &listed[..down_to_selected.min(listed.len())]);
                }
                Rows::Found(rows)
            }
            Listing::Mailbox(mailbox) => Rows::Mailbox(mailbox, store.threads(mailbox).unwrap_or_default()),
            Listing::Nothing => Rows::Nothing,
        };
        self.any_word = any_word;
        self.listing = listing;
        self.list.update(cx, |list, cx| {
            let before = list.selected_index().map(|index| index.row);
            let selected = before.and_then(|row| list.delegate_mut().row(row, cx).cloned());
            list.delegate_mut().set_rows(rows);
            let rows = list.delegate().len();
            let kept = selected
                .filter(|_| !new_search)
                .and_then(|row| list.delegate().index_of(&row));
            let in_its_place = before
                .filter(|_| unchanged)
                .map(|row| row.min(rows.saturating_sub(1)));
            let after = kept.or(in_its_place).or(Some(0)).filter(|_| rows > 0);
            list.set_selected_index(after.map(IndexPath::new), window, cx);
            if after != before || !unchanged {
                list.scroll_to_selected_item(window, cx);
            }
            cx.notify();
        });
        self.show_selected(cx);
        cx.notify();
    }

    fn selected(&self, cx: &mut Context<Self>) -> Option<ThreadRow> {
        self.list.update(cx, |list, cx| {
            let row = list.selected_index()?.row;
            list.delegate_mut().row(row, cx).cloned()
        })
    }

    fn account_of(&self, mailbox: MailboxId) -> Option<&MailboxEntry> {
        self.mailboxes.iter().find(|entry| entry.id == mailbox)
    }

    fn thread_messages(&self, row: &ThreadRow, cx: &App) -> Vec<StoredMessage> {
        if self.list.read(cx).delegate().searching() {
            return Vec::new();
        }
        let store = self.mail.read(cx).store();
        store.thread_messages(row.mailbox, row.thread).unwrap_or_default()
    }

    fn show_selected(&mut self, cx: &mut Context<Self>) {
        let Some(row) = self.selected(cx) else {
            self.reader
                .update(cx, |reader, cx| reader.clear("No message selected.", cx));
            return;
        };
        let Some(account) = self.account_of(row.mailbox).map(|mailbox| mailbox.account) else {
            return;
        };
        let messages = self.thread_messages(&row, cx);
        let opened = self
            .opened
            .and_then(|opened| messages.iter().find(|message| message.id == opened));
        let shown = opened.cloned().map_or(row, thread_list::found);
        self.opened = Some(shown.message);
        let Some(uid) = shown.uid else {
            self.reader.update(cx, |reader, cx| {
                reader.clear(
                    "This message is still being moved. It opens once the server has it.",
                    cx,
                )
            });
            return;
        };
        let key = MailKey {
            account,
            mailbox: shown.mailbox,
            uid,
        };
        let mut message = OpenMessage {
            key,
            message: shown.message,
            subject: labels::subject(shown.subject.as_deref()).into(),
            sender: shown
                .from
                .first()
                .map_or_else(|| "(no sender)".to_owned(), mail_mime::display_address)
                .into(),
            date: shown
                .date
                .map(|date| dates::full(date, &self.zone))
                .unwrap_or_default()
                .into(),
            body: Body::Preparing,
            thread: self.thread_entries(&messages),
        };
        let id = (key, shown.message);
        let reader = self.reader.read(cx);
        let parsing = self.parsing.as_ref().is_some_and(|(parsing, _)| *parsing == id);
        let needs_body = reader.shown() != Some(id) || (reader.waits_for_body() && !parsing);
        if needs_body {
            message.body = match self.mail.update(cx, |mail, _| mail.body(account, shown.message)) {
                BodyState::Downloaded => {
                    self.parse_in_background(key, shown.message, cx);
                    Body::Preparing
                }
                BodyState::Fetching => Body::Fetching,
                BodyState::Offline => Body::Offline,
                BodyState::Failed(error) => Body::Failed(error.into()),
            };
        }
        self.reader.update(cx, |reader, cx| reader.show(message, cx));
    }

    fn thread_entries(&self, messages: &[StoredMessage]) -> Vec<ThreadEntry> {
        if messages.len() < 2 {
            return Vec::new();
        }
        let now = SystemTime::now();
        messages
            .iter()
            .map(|message| {
                let envelope = &message.envelope;
                ThreadEntry {
                    message: message.id,
                    sender: labels::sender(envelope.from.first()).into(),
                    subject: envelope.subject.clone().unwrap_or_default().into(),
                    date: envelope
                        .date
                        .map(|date| dates::short(date, now, &self.zone))
                        .unwrap_or_default()
                        .into(),
                    unread: !message.flags.seen,
                }
            })
            .collect()
    }

    fn parse_in_background(&mut self, key: MailKey, message: MessageId, cx: &mut Context<Self>) {
        let bodies = self.mail.read(cx).bodies();
        let parsing = cx.background_spawn(async move {
            match bodies.read(message) {
                Ok(Some(raw)) => Body::parse(&raw),
                Ok(None) => Body::Failed("the downloaded copy is missing".into()),
                Err(error) => Body::Failed(error.into()),
            }
        });
        let task = cx.spawn(async move |this, cx| {
            let body = parsing.await;
            this.update(cx, |this, cx| {
                this.parsing = None;
                this.reader
                    .update(cx, |reader, cx| reader.set_body(key, message, body, cx));
            })
            .ok();
        });
        self.parsing = Some(((key, message), task));
    }

    /// Shows the message at `key` in its mailbox's list and in the reader, and marks it read, as a
    /// click on its notification asks.
    pub fn open_message(&mut self, key: MailKey, window: &mut Window, cx: &mut Context<Self>) {
        if self.account_of(key.mailbox).is_none() {
            return;
        }
        let store = self.mail.read(cx).store();
        let Some(message) = store.message_at(key.mailbox, key.uid).ok().flatten() else {
            return;
        };
        let id = message.id;
        let row = thread_list::found(message);
        self.select_mailbox(key.mailbox, window, cx);
        let Some(index) = self.list.read(cx).delegate().index_of(&row) else {
            return;
        };
        self.opened = Some(id);
        self.list.update(cx, |list, cx| {
            list.set_selected_index(Some(IndexPath::new(index)), window, cx);
            list.scroll_to_selected_item(window, cx);
        });
        self.show_selected(cx);
        self.mark_shown_read(window, cx);
    }

    pub(crate) fn select_mailbox(&mut self, mailbox: MailboxId, window: &mut Window, cx: &mut Context<Self>) {
        self.current = Some(mailbox);
        self.search
            .update(cx, |search, cx| search.set_value("", window, cx));
        self.list.update(cx, |list, cx| {
            list.set_selected_index(None, window, cx);
            list.focus(window, cx);
        });
        self.refresh(window, cx);
    }

    fn open_setup(&mut self, cancellable: bool, window: &mut Window, cx: &mut Context<Self>) {
        let mail = self.mail.clone();
        let setup = cx.new(|cx| AccountSetup::new(mail, cancellable, window, cx));
        self._subscriptions.push(cx.subscribe_in(
            &setup,
            window,
            |this, _, event: &SetupEvent, window, cx| {
                this.setup = None;
                if *event == SetupEvent::Added {
                    this.reload(window, cx);
                }
                this.list.update(cx, |list, cx| list.focus(window, cx));
                cx.notify();
            },
        ));
        self.setup = Some(setup);
        cx.notify();
    }

    fn on_mail_event(
        &mut self,
        _: &Entity<Mail>,
        event: &MailEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            MailEvent::Changed => self.reload(window, cx),
            MailEvent::Body(_) => self.show_selected(cx),
            MailEvent::Problem(problem) => window.push_notification(problem.clone(), cx),
            MailEvent::Sent => window.push_notification("Message sent.", cx),
            MailEvent::Inbox(_) => {}
        }
    }

    fn on_list_event(
        &mut self,
        _: &Entity<ListState<ThreadList>>,
        event: &ListEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ListEvent::Select(_) => {
                self.show_selected(cx);
                self.mark_shown_read_soon(window, cx);
            }
            ListEvent::Confirm(_) => {
                self.show_selected(cx);
                self.mark_shown_read(window, cx);
            }
            ListEvent::Cancel => self.show_selected(cx),
        }
    }

    fn on_search_event(
        &mut self,
        _: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => self.refresh(window, cx),
            InputEvent::PressEnter { .. } => self.open_first_result(window, cx),
            InputEvent::Focus | InputEvent::Blur => {}
        }
    }

    fn on_reader_event(
        &mut self,
        _: &Entity<Reader>,
        event: &ReaderEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match *event {
            ReaderEvent::Retry { account, message } => {
                self.mail.update(cx, |mail, _| mail.retry(account, message));
                self.show_selected(cx);
            }
            ReaderEvent::Open(message) => {
                self.opened = Some(message);
                self.show_selected(cx);
                self.mark_shown_read(window, cx);
            }
        }
    }

    fn open_first_result(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.list.update(cx, |list, cx| {
            list.focus(window, cx);
            if list.delegate().len() > 0 {
                list.set_selected_index(Some(IndexPath::new(0)), window, cx);
                list.scroll_to_selected_item(window, cx);
            }
        });
        if self.selected_row(cx).is_some() {
            self.show_selected(cx);
            self.mark_shown_read(window, cx);
        }
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search
            .update(cx, |search, cx| search.set_value("", window, cx));
        self.refresh(window, cx);
        self.list.update(cx, |list, cx| list.focus(window, cx));
    }

    fn selected_messages(&mut self, cx: &mut Context<Self>) -> Option<(ThreadRow, AccountId, Messages)> {
        let row = self.selected(cx)?;
        let uids = if self.list.read(cx).delegate().searching() {
            row.uid.into_iter().collect()
        } else {
            let thread = self.thread_messages(&row, cx);
            thread.iter().filter_map(|message| message.uid).collect()
        };
        let (account, messages) = self.messages(row.mailbox, uids)?;
        Some((row, account, messages))
    }

    fn messages(&self, mailbox: MailboxId, uids: Vec<Uid>) -> Option<(AccountId, Messages)> {
        let mailbox = self.account_of(mailbox)?;
        if uids.is_empty() {
            return None;
        }
        let messages = Messages {
            mailbox: mailbox.name.clone(),
            uid_validity: mailbox.uid_validity?,
            uids,
        };
        Some((mailbox.account, messages))
    }

    fn queue(&mut self, account: AccountId, action: MailAction, window: &mut Window, cx: &mut Context<Self>) {
        let queued = self.mail.update(cx, |mail, cx| mail.queue(account, &action, cx));
        if let Err(error) = queued {
            window.push_notification(format!("That didn't work: {error}"), cx);
        }
    }

    fn move_to(&mut self, role: MailboxRole, window: &mut Window, cx: &mut Context<Self>) {
        let Some((row, account, messages)) = self.selected_messages(cx) else {
            return;
        };
        let Some(to) = self
            .mailboxes
            .iter()
            .find(|mailbox| mailbox.account == account && mailbox.role == Some(role))
        else {
            window.push_notification(format!("This account has no {} mailbox.", role_name(role)), cx);
            return;
        };
        if to.id == row.mailbox {
            return;
        }
        let to = to.name.clone();
        self.queue(account, MailAction::Move { messages, to }, window, cx);
    }

    fn set_flag(
        &mut self,
        flags: Flags,
        mode: impl FnOnce(&ThreadRow) -> Option<StoreMode>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((row, account, messages)) = self.selected_messages(cx) else {
            return;
        };
        if let Some(mode) = mode(&row) {
            self.queue(
                account,
                MailAction::Flag {
                    messages,
                    mode,
                    flags,
                },
                window,
                cx,
            );
        }
    }

    fn archive(&mut self, _: &Archive, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(MailboxRole::Archive, window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(MailboxRole::Trash, window, cx);
    }

    fn toggle_flag(&mut self, _: &ToggleFlag, window: &mut Window, cx: &mut Context<Self>) {
        let flagged = Flags {
            flagged: true,
            ..Flags::default()
        };
        self.set_flag(
            flagged,
            |row| {
                Some(if row.flagged {
                    StoreMode::Remove
                } else {
                    StoreMode::Add
                })
            },
            window,
            cx,
        );
    }

    fn toggle_read(&mut self, _: &ToggleRead, window: &mut Window, cx: &mut Context<Self>) {
        self.marking_read = None;
        self.set_flag(
            seen(),
            |row| {
                Some(if row.unread {
                    StoreMode::Add
                } else {
                    StoreMode::Remove
                })
            },
            window,
            cx,
        );
    }

    fn mark_shown_read_soon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = self.reader.read(cx).shown() else {
            return;
        };
        let marking = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(MARK_READ_AFTER).await;
            this.update_in(cx, |this, window, cx| {
                this.marking_read = None;
                if this.reader.read(cx).shown() == Some(shown) {
                    this.mark_shown_read(window, cx);
                }
            })
            .ok();
        });
        self.marking_read = Some(marking);
    }

    fn mark_shown_read(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marking_read = None;
        let Some(key) = self.reader.read(cx).key() else {
            return;
        };
        crate::desktop::read(key, cx);
        let store = self.mail.read(cx).store();
        let shown = store.message_at(key.mailbox, key.uid).ok().flatten();
        let unread = shown.is_some_and(|message| !message.flags.seen);
        if !unread {
            return;
        }
        if let Some((account, messages)) = self.messages(key.mailbox, vec![key.uid]) {
            let action = MailAction::Flag {
                messages,
                mode: StoreMode::Add,
                flags: seen(),
            };
            self.queue(account, action, window, cx);
        }
    }

    /// The account a new message comes from: the shown mailbox's, or the first.
    fn sending_account(&self, cx: &App) -> Option<AccountId> {
        let shown = self
            .current
            .and_then(|current| self.account_of(current))
            .map(|mailbox| mailbox.account);
        shown.or_else(|| {
            self.mail
                .read(cx)
                .accounts()
                .first()
                .map(|state| state.account.id)
        })
    }

    fn new_message(&mut self, _: &NewMessage, window: &mut Window, cx: &mut Context<Self>) {
        let Some(account) = self.sending_account(cx) else {
            return;
        };
        self.close_compose(cx);
        let draft = self.mail.update(cx, |mail, _| {
            if let Some(draft) = mail.draft_for(account, None) {
                return Some(draft);
            }
            let state = mail.accounts().iter().find(|state| state.account.id == account)?;
            let draft = mail_mime::Draft::new(&state.account.identities.default_identity());
            Some(compose::local_draft(mail.new_draft_id(), account, None, draft))
        });
        if let Some(draft) = draft {
            self.open_compose(draft, window, cx);
        }
    }

    /// Opens the draft answering the message in the reader that way, the one being written or a
    /// new one with its headers and quote, once the message is read off the UI thread.
    fn answer(&mut self, answer: Answer, window: &mut Window, cx: &mut Context<Self>) {
        let Some((key, message)) = self.reader.read(cx).shown() else {
            return;
        };
        self.close_compose(cx);
        let mail = self.mail.read(cx);
        if let Some(draft) = mail.draft_for(key.account, Some((message, answer))) {
            self.open_compose(draft, window, cx);
            return;
        }
        let Some(state) = mail
            .accounts()
            .iter()
            .find(|state| state.account.id == key.account)
        else {
            return;
        };
        let identities = state.account.identities.clone();
        let bodies = mail.bodies();
        let preparing = cx.background_spawn(async move {
            let raw = bodies
                .read(message)?
                .ok_or("Open the message once it has downloaded to answer it.")?;
            let original = mail_mime::parse(&raw);
            Ok::<_, String>(match answer {
                Answer::Reply => mail_mime::Draft::reply(&original, &identities, false),
                Answer::ReplyAll => mail_mime::Draft::reply(&original, &identities, true),
                Answer::Forward => {
                    mail_mime::Draft::forward(&original, &identities.for_reply(&original.envelope))
                }
            })
        });
        self.opening = Some(cx.spawn_in(window, async move |this, cx| {
            let prepared = preparing.await;
            this.update_in(cx, |this, window, cx| {
                this.opening = None;
                match prepared {
                    Ok(draft) => {
                        let id = this.mail.update(cx, |mail, _| mail.new_draft_id());
                        let draft = compose::local_draft(id, key.account, Some((message, answer)), draft);
                        this.open_compose(draft, window, cx);
                    }
                    Err(problem) => window.push_notification(problem, cx),
                }
            })
            .ok();
        }));
    }

    /// Keeps the draft in the compose pane, typing of the last few seconds included, and closes
    /// the pane, so the draft read from the store next is the latest.
    fn close_compose(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = self.compose.take() {
            open.update(cx, |open, cx| open.close(cx));
        }
    }

    fn open_compose(&mut self, draft: engine::LocalDraft, window: &mut Window, cx: &mut Context<Self>) {
        self.close_compose(cx);
        let mail = self.mail.clone();
        let compose = cx.new(|cx| Compose::new(mail, draft, window, cx));
        self.compose_closed = Some(
            cx.subscribe_in(&compose, window, |this, _, _: &Closed, window, cx| {
                this.compose = None;
                this.compose_closed = None;
                this.list.update(cx, |list, cx| list.focus(window, cx));
                cx.notify();
            }),
        );
        self.compose = Some(compose);
        cx.notify();
    }

    fn focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |search, cx| search.focus(window, cx));
    }

    fn add_account(&mut self, _: &AddAccount, window: &mut Window, cx: &mut Context<Self>) {
        if self.setup.is_none() {
            self.open_setup(true, window, cx);
        }
    }

    fn open_palette(&mut self, _: &OpenPalette, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let several_accounts = self.mail.read(cx).accounts().len() > 1;
        let mut entries = vec![
            Entry::action("Archive", Archive),
            Entry::action("Delete", Delete),
            Entry::action("Flag or unflag", ToggleFlag),
            Entry::action("Mark as read or unread", ToggleRead),
            Entry::action("Search", FocusSearch),
            Entry::action("New message", NewMessage),
            Entry::action("Reply", Reply),
            Entry::action("Reply all", ReplyAll),
            Entry::action("Forward", Forward),
            Entry::action("Next message in the thread", NextInThread),
            Entry::action("Previous message in the thread", PreviousInThread),
            Entry::action("Simplified view", ToggleSimplified),
            Entry::action("Load or block remote content", ToggleRemoteContent),
            Entry::action("Add an account", AddAccount),
        ];
        let accounts = self.mail.read(cx).accounts();
        entries.extend(self.mailboxes.iter().map(|mailbox| {
            let label = match accounts.iter().find(|state| state.account.id == mailbox.account) {
                Some(state) if several_accounts => format!("Go to {} – {}", mailbox.label(), state.email()),
                _ => format!("Go to {}", mailbox.label()),
            };
            Entry {
                label: label.into(),
                run: Run::Mailbox(mailbox.id),
            }
        }));
        let list = self.list.read(cx).focus_handle(cx);
        palette::open(entries, cx.entity().downgrade(), list, window, cx);
    }

    fn render_sidebar(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let searching = self.list.read(cx).delegate().searching();
        let mail = self.mail.read(cx);
        let groups: Vec<_> = mail
            .accounts()
            .iter()
            .map(|state| {
                let email = state.email();
                let rows = self
                    .mailboxes
                    .iter()
                    .filter(|mailbox| mailbox.account == state.account.id)
                    .map(|mailbox| {
                        let id = mailbox.id;
                        let label = mailbox.label();
                        SidebarMenuItem::from(
                            MailboxRow::new(label.clone(), mailbox.icon())
                                .id(SharedString::from(format!("{email}/{label}")))
                                .unread(mailbox.unread)
                                .active(!searching && self.current == Some(id)),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| this.select_mailbox(id, window, cx)))
                    });
                SidebarGroup::new(email.clone()).child(SidebarMenu::new().children(rows))
            })
            .collect();
        let statuses: Vec<_> = mail
            .accounts()
            .iter()
            .filter_map(|state| Some(format!("{}: {}", state.email(), state.status_line()?)))
            .collect();
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        Sidebar::new("mailboxes")
            .collapsed(compact)
            .children(groups)
            .footer(
                v_flex()
                    .w_full()
                    .gap(space.sm)
                    .when(!compact, |footer| {
                        footer.children(statuses.into_iter().map(|status| {
                            div()
                                .text_role(TextRole::Meta)
                                .text_color(theme.muted_foreground)
                                .child(status)
                        }))
                    })
                    .child(
                        ToolbarButton::new(
                            "add-account",
                            IconName::Plus,
                            "Add account",
                            &AddAccount,
                            WINDOW_KEY_CONTEXT,
                        )
                        .when(compact, ToolbarButton::icon_only),
                    ),
            )
    }

    fn render_list_column(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let searching = self.list.read(cx).delegate().searching();
        let title = if searching {
            "Search".to_owned()
        } else {
            self.current
                .and_then(|current| self.account_of(current))
                .map(MailboxEntry::label)
                .unwrap_or_default()
        };
        let unread = self
            .current
            .and_then(|current| self.account_of(current))
            .map_or(0, |mailbox| mailbox.unread);
        let rows = self.list.read(cx).delegate().len();
        let count = match (searching, rows, unread) {
            (true, 1, _) => "1 message".to_owned(),
            (true, rows, _) => format!("{rows} messages"),
            (false, _, unread) => format!("{unread} unread"),
        };
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        v_flex()
            .w(theme::message_list_width())
            .flex_shrink_0()
            .border_r_1()
            .border_color(theme.border)
            .child(
                v_flex()
                    .px(space.md)
                    .pt(space.md)
                    .pb(space.sm)
                    .gap(space.sm)
                    .child(
                        h_flex()
                            .gap(space.sm)
                            .child(div().text_role(TextRole::Title).child(title))
                            .child(
                                div()
                                    .text_role(TextRole::Chrome)
                                    .text_color(theme.muted_foreground)
                                    .child(count),
                            ),
                    )
                    .child(
                        div()
                            .on_action(cx.listener(|this, _: &Escape, window, cx| {
                                this.clear_search(window, cx);
                            }))
                            .child(
                                Input::new(&self.search)
                                    .prefix(Icon::new(IconName::Search).small())
                                    .cleanable(true)
                                    .aria_label("Search mail"),
                            ),
                    )
                    .when(searching && self.any_word, |header| {
                        header.child(
                            div()
                                .id("any-word-notice")
                                .text_role(TextRole::Chrome)
                                .text_color(theme.muted_foreground)
                                .child(
                                    "No message has all of these words. Showing messages with any of them.",
                                )
                                .test_support(),
                        )
                    }),
            )
            .child(
                div()
                    .key_context(LIST_KEY_CONTEXT)
                    .capture_action(cx.listener(|this, _: &Confirm, window, cx| {
                        if this.selected_row(cx).is_some() {
                            this.reader.focus_handle(cx).focus(window, cx);
                        }
                    }))
                    .flex_1()
                    .min_h_0()
                    .child(List::new(&self.list).scrollbar_visible(rows > 0).size_full()),
            )
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.selected_row(cx).is_some();
        let space = cx.theme().spacing_tokens();
        let button = |id: &'static str, icon, label: &'static str, action: &dyn gpui_kit::Action| {
            ToolbarButton::new(id, icon, label, action, WINDOW_KEY_CONTEXT)
                .icon_only()
                .disabled(!selected)
        };
        h_flex()
            .px(space.xl)
            .pt(space.md)
            .gap(space.xs)
            .child(button("archive", IconName::Archive, "Archive", &Archive))
            .child(button("delete", IconName::Trash, "Delete", &Delete))
            .child(button("flag", IconName::Flag, "Flag or unflag", &ToggleFlag))
            .child(button(
                "read",
                IconName::MailOpen,
                "Mark as read or unread",
                &ToggleRead,
            ))
            .child(button("reply", IconName::Reply, "Reply", &Reply))
            .child(button("reply-all", IconName::ReplyAll, "Reply all", &ReplyAll))
            .child(button("forward", IconName::Forward, "Forward", &Forward))
            .child(div().flex_1())
            .child(
                ToolbarButton::new(
                    "new-message",
                    IconName::SquarePen,
                    "New message",
                    &NewMessage,
                    WINDOW_KEY_CONTEXT,
                )
                .icon_only(),
            )
            .child(
                ToolbarButton::new(
                    "palette",
                    IconName::Ellipsis,
                    "Commands",
                    &OpenPalette,
                    WINDOW_KEY_CONTEXT,
                )
                .icon_only(),
            )
    }
}

impl Render for Inbox {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (background, foreground) = (theme.background, theme.foreground);
        if let Some(setup) = &self.setup {
            return div()
                .size_full()
                .bg(background)
                .text_color(foreground)
                .child(setup.clone())
                .into_any_element();
        }
        let compact =
            window.viewport_size().width < theme::compact_sidebar_below().to_pixels(window.rem_size());
        h_flex()
            .key_context(WINDOW_KEY_CONTEXT)
            .on_action(cx.listener(|this, _: &ToggleRemoteContent, _, cx| {
                this.reader
                    .update(cx, |reader, cx| reader.toggle_remote_content(cx));
            }))
            .on_action(cx.listener(|this, _: &RetryRemoteContent, _, cx| {
                this.reader
                    .update(cx, |reader, cx| reader.retry_remote_content(cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleSimplified, _, cx| {
                this.reader.update(cx, |reader, cx| reader.toggle_simplified(cx));
            }))
            .on_action(cx.listener(|this, _: &NextInThread, _, cx| {
                this.reader
                    .update(cx, |reader, cx| reader.open_in_thread(true, cx));
            }))
            .on_action(cx.listener(|this, _: &PreviousInThread, _, cx| {
                this.reader
                    .update(cx, |reader, cx| reader.open_in_thread(false, cx));
            }))
            .on_action(cx.listener(Self::archive))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::toggle_flag))
            .on_action(cx.listener(Self::toggle_read))
            .on_action(cx.listener(Self::focus_search))
            .on_action(cx.listener(Self::open_palette))
            .on_action(cx.listener(Self::add_account))
            .on_action(cx.listener(Self::new_message))
            .on_action(cx.listener(|this, _: &Reply, window, cx| this.answer(Answer::Reply, window, cx)))
            .on_action(
                cx.listener(|this, _: &ReplyAll, window, cx| this.answer(Answer::ReplyAll, window, cx)),
            )
            .on_action(cx.listener(|this, _: &Forward, window, cx| this.answer(Answer::Forward, window, cx)))
            .on_action(cx.listener(|this, _: &FocusMessageList, window, cx| {
                this.list.update(cx, |list, cx| list.focus(window, cx));
            }))
            .items_stretch()
            .size_full()
            .bg(background)
            .text_color(foreground)
            .child(self.render_sidebar(compact, cx))
            .child(self.render_list_column(cx))
            .child(match &self.compose {
                Some(compose) => div().flex_1().min_w_0().child(compose.clone()),
                None => v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(self.render_toolbar(cx))
                    .child(self.reader.clone()),
            })
            .into_any_element()
    }
}

fn seen() -> Flags {
    Flags {
        seen: true,
        ..Flags::default()
    }
}

fn role_name(role: MailboxRole) -> &'static str {
    match role {
        MailboxRole::Inbox => "Inbox",
        MailboxRole::Sent => "Sent",
        MailboxRole::Drafts => "Drafts",
        MailboxRole::Trash => "Trash",
        MailboxRole::Archive => "Archive",
        MailboxRole::Junk => "Junk",
    }
}

fn mailboxes(mail: &Mail) -> Vec<MailboxEntry> {
    let store = mail.store();
    let mut entries = Vec::new();
    for state in mail.accounts() {
        let account = state.account.id;
        let mut mailboxes: Vec<_> = store
            .mailboxes_with_unread(account)
            .unwrap_or_default()
            .into_iter()
            .map(|(id, mailbox, unread)| MailboxEntry {
                account,
                id,
                role: mailbox.role,
                uid_validity: mailbox.sync.map(|sync| sync.uid_validity),
                unread,
                name: mailbox.name,
            })
            .collect();
        mailboxes.sort_by_key(MailboxEntry::order);
        entries.extend(mailboxes);
    }
    entries
}

/// Puts the `listed` rows, those a search listed down to the selected one, that it no longer
/// finds back where they were, as they are now, so acting on one (opening it in an `is:unread`
/// search marks it read) neither swaps the message on screen for another nor shifts the rows
/// above it until the search changes. Rows below the selection that it no longer finds leave, and
/// the list keeps to [`SEARCH_RESULTS`], so mail arriving while a search is open doesn't grow it.
fn keep_listed(store: &Store, rows: &mut Vec<ThreadRow>, listed: &[ThreadRow]) {
    for (index, row) in listed.iter().enumerate() {
        if rows.iter().any(|found| found.message == row.message) {
            continue;
        }
        if let Some(message) = store.message(row.message).ok().flatten() {
            rows.insert(index.min(rows.len()), thread_list::found(message));
        }
    }
    rows.truncate(SEARCH_RESULTS);
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{FocusHandle, TestAppContext, WindowOptions};

    use super::*;

    struct Probe {
        typing: FocusHandle,
        reading: FocusHandle,
        toggles: usize,
    }

    impl Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .key_context(WINDOW_KEY_CONTEXT)
                .on_action(cx.listener(|this, _: &ToggleSimplified, _, _| this.toggles += 1))
                .child(
                    div()
                        .id("field")
                        .key_context("Input")
                        .track_focus(&self.typing)
                        .size_full(),
                )
                .child(div().id("list").track_focus(&self.reading).size_full())
        }
    }

    #[gpui_kit::test]
    async fn single_letter_keys_do_not_fire_while_a_text_input_has_focus(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            init(cx);
        });
        let opening = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|cx| Probe {
                    typing: cx.focus_handle(),
                    reading: cx.focus_handle(),
                    toggles: 0,
                })
            })
        });
        let (window, probe) = opening.await.expect("open the probe window");
        let press_v = |cx: &mut TestAppContext, focus: fn(&Probe) -> FocusHandle| {
            cx.update_window(window, |_, window, cx| {
                window.focus(&focus(probe.read(cx)), cx);
                window.render_frame(cx);
                window.press("v", cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update(|cx| probe.read(cx).toggles)
        };
        let typing = press_v(cx, |probe| probe.typing.clone());
        let reading = press_v(cx, |probe| probe.reading.clone());
        assert_eq!((typing, reading), (0, 1));
    }

    #[gpui_kit::test]
    async fn retry_shows_a_body_that_failed_to_download_once_it_is_there(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::Profile::scratch(directory.path());
        let (database, key) = (profile.database.clone(), profile.key.clone());
        let mut store = mail_store::Store::open(&database, &key).unwrap();
        let account = crate::demo::seed(&mut store, 0).unwrap();
        let (inbox, _) = store
            .mailboxes(account)
            .unwrap()
            .into_iter()
            .find(|(_, mailbox)| mailbox.role == Some(MailboxRole::Inbox))
            .unwrap();
        let newest = engine::MessageSummary {
            uid: Uid::new(100).unwrap(),
            flags: Flags::default(),
            envelope: engine::Envelope {
                subject: Some("Not downloaded yet".into()),
                date: Some(SystemTime::now()),
                ..engine::Envelope::default()
            },
            modseq: None,
        };
        let message = store.add_messages(inbox, &[newest]).unwrap()[0];
        drop(store);
        let mail = cx.update(|cx| Mail::open(profile, cx)).unwrap();
        let shared = mail.clone();
        let opening = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Inbox::new(shared, window, cx))
            })
        });
        let (window, view) = opening.await.expect("open the inbox window");
        let refused = Err(engine::Error::Protocol("BAD try again".into()));
        mail.update(cx, |mail, cx| mail.report_body(account, message, refused, cx));
        let reader = cx.update(|cx| view.read(cx).reader().clone());
        let failed = cx.update(|cx| reader.read(cx).notice());
        let mut store = mail_store::Store::open(&database, &key).unwrap();
        store
            .save_body(message, b"Content-Type: text/plain\r\n\r\nHere at last.\r\n")
            .unwrap();
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("retry-download", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            (failed.as_deref(), cx.update(|cx| reader.read(cx).notice())),
            (
                Some("The message didn't download: protocol error: BAD try again"),
                None
            )
        );
    }

    #[gpui_kit::test]
    async fn an_account_with_no_mailboxes_stored_yet_is_not_shown_as_a_search(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::Profile::scratch(directory.path());
        let mut store = mail_store::Store::open(&profile.database, &profile.key).unwrap();
        let account = crate::demo::seed(&mut store, 0).unwrap();
        for (mailbox, _) in store.mailboxes(account).unwrap() {
            store.remove_mailbox(mailbox).unwrap();
        }
        drop(store);
        let mail = cx.update(|cx| Mail::open(profile, cx)).unwrap();
        let opening = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Inbox::new(mail, window, cx))
            })
        });
        let (_, view) = opening.await.expect("open the inbox window");
        cx.run_until_parked();
        let shown = cx.update(|cx| {
            let inbox = view.read(cx);
            let list = inbox.list.read(cx).delegate();
            (inbox.setup.is_some(), list.searching(), list.len())
        });
        assert_eq!(shown, (false, false, 0));
    }

    #[gpui_kit::test]
    async fn a_new_message_asked_for_again_reopens_with_what_was_just_typed(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::Profile::scratch(directory.path());
        let mut store = mail_store::Store::open(&profile.database, &profile.key).unwrap();
        crate::demo::seed(&mut store, 0).unwrap();
        drop(store);
        let mail = cx.update(|cx| Mail::open(profile, cx)).unwrap();
        let opening = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Inbox::new(mail, window, cx))
            })
        });
        let (window, view) = opening.await.expect("open the inbox window");
        let new_message = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                view.update(cx, |inbox, cx| inbox.new_message(&NewMessage, window, cx));
                window.render_frame(cx);
            })
            .unwrap();
            cx.run_until_parked();
        };
        new_message(cx);
        cx.update_window(window, |_, window, cx| window.input("grace@example.org", cx))
            .unwrap();
        new_message(cx);
        let to = cx.update(|cx| {
            let compose = view.read(cx).compose().expect("the compose pane is open");
            compose.read(cx).draft(cx).to
        });
        assert_eq!(
            to,
            [engine::Address {
                name: None,
                email: "grace@example.org".into()
            }]
        );
    }

    fn entry(name: &str, role: Option<MailboxRole>) -> MailboxEntry {
        MailboxEntry {
            account: AccountId(1),
            id: MailboxId(1),
            name: name.into(),
            role,
            uid_validity: None,
            unread: 0,
        }
    }

    #[test]
    fn special_mailboxes_come_first_in_a_fixed_order() {
        let mut mailboxes = [
            entry("Projects", None),
            entry("Deleted Items", Some(MailboxRole::Trash)),
            entry("Sent Items", Some(MailboxRole::Sent)),
            entry("INBOX", Some(MailboxRole::Inbox)),
            entry("Lists", None),
        ];
        mailboxes.sort_by_key(MailboxEntry::order);
        let labels: Vec<_> = mailboxes.iter().map(MailboxEntry::label).collect();
        assert_eq!(labels, ["Inbox", "Sent", "Trash", "Lists", "Projects"]);
    }
}
