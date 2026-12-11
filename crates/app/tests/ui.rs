use std::time::{Duration, SystemTime};

use app::{BodyView, Inbox, Mail, MailEvent, Profile, Reader, Remote};
use engine::{
    AccountId, Address, Envelope, FlagUpdate, Flags, MailKey, MailboxId, MailboxRole, MessageId,
    MessageSummary, Query, Uid,
};
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::{ElementSnapshot, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, ElementId, Entity, Role, ScrollDelta, TestAppContext, Window,
    WindowBounds, WindowOptions, point, px, size,
};
use mail_store::{Order, Store, ThreadRow};
use tempfile::TempDir;

/// Generated messages under the five newsletters.
const GENERATED: usize = 20;
/// Stored ids, which name the reader's elements: the generated messages are stored newest first,
/// then the newsletters.
const NEWEST_GENERATED: u64 = 1;
const NEWEST_NEWSLETTER: u64 = GENERATED as u64 + 1;
/// The most messages a search lists.
const SEARCH_RESULTS: usize = 200;

struct Opened {
    directory: TempDir,
    window: AnyWindowHandle,
    inbox: Entity<Inbox>,
}

async fn open_with(cx: &mut TestAppContext, prepare: impl FnOnce(&mut Store)) -> Opened {
    cx.update(|cx| {
        gpui_kit::init(cx);
        app::init(cx);
    });
    let directory = tempfile::tempdir().unwrap();
    let profile = Profile::scratch(directory.path());
    let mut store = Store::open(&profile.database, &profile.key).unwrap();
    prepare(&mut store);
    drop(store);
    let mail = cx.update(|cx| Mail::open(profile, cx)).unwrap();
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            Default::default(),
            app::theme::window_size(),
        ))),
        ..Default::default()
    };
    let opening = cx.update(|cx| {
        gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Inbox::new(mail, window, cx))
        })
    });
    let (window, inbox) = opening.await.expect("open the inbox window");
    settle(cx, window);
    Opened {
        directory,
        window,
        inbox,
    }
}

async fn open_inbox(cx: &mut TestAppContext) -> Opened {
    open_with(cx, |store| {
        app::demo::seed(store, GENERATED).unwrap();
    })
    .await
}

fn press(cx: &mut TestAppContext, window: AnyWindowHandle, key: &str) {
    cx.update_window(window, |_, window, cx| window.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}

fn settle(cx: &mut TestAppContext, window: AnyWindowHandle) {
    for _ in 0..4 {
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    }
}

fn selected_row(cx: &mut TestAppContext, inbox: &Entity<Inbox>) -> Option<usize> {
    cx.update(|cx| inbox.read(cx).selected_row(cx))
}

fn reader(cx: &mut TestAppContext, inbox: &Entity<Inbox>) -> Entity<Reader> {
    cx.update(|cx| inbox.read(cx).reader().clone())
}

fn mailbox(cx: &mut TestAppContext, inbox: &Entity<Inbox>, role: MailboxRole) -> MailboxId {
    account_mailbox(cx, inbox, 0, role)
}

/// The mailbox with `role` of the `account`th account.
fn account_mailbox(
    cx: &mut TestAppContext,
    inbox: &Entity<Inbox>,
    account: usize,
    role: MailboxRole,
) -> MailboxId {
    cx.update(|cx| {
        let mail = inbox.read(cx).mail().read(cx);
        let account = mail.accounts()[account].account.id;
        let mailboxes = mail.store().mailboxes(account).unwrap();
        mailboxes
            .into_iter()
            .find(|(_, mailbox)| mailbox.role == Some(role))
            .map(|(id, _)| id)
            .unwrap()
    })
}

/// The rows of `mailbox`, newest thread first.
fn rows(cx: &mut TestAppContext, inbox: &Entity<Inbox>, mailbox: MailboxId) -> Vec<ThreadRow> {
    cx.update(|cx| {
        let store = inbox.read(cx).mail().read(cx).store();
        let threads = store.threads(mailbox).unwrap();
        store.thread_rows(mailbox, &threads).unwrap()
    })
}

#[gpui_kit::test]
async fn the_newest_message_starts_selected(cx: &mut TestAppContext) {
    let opened = open_inbox(cx).await;
    assert_eq!(selected_row(cx, &opened.inbox), Some(0));
}

#[gpui_kit::test]
async fn pressing_j_moves_the_selection_down(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    press(cx, *window, "j");
    press(cx, *window, "j");
    assert_eq!(selected_row(cx, inbox), Some(2));
}

#[gpui_kit::test]
async fn pressing_k_moves_the_selection_up(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    press(cx, *window, "j");
    press(cx, *window, "j");
    press(cx, *window, "k");
    assert_eq!(selected_row(cx, inbox), Some(1));
}

#[gpui_kit::test]
async fn arrow_keys_move_the_selection(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    press(cx, *window, "down");
    press(cx, *window, "down");
    press(cx, *window, "up");
    assert_eq!(selected_row(cx, inbox), Some(1));
}

#[gpui_kit::test]
async fn the_selected_newsletter_is_laid_out_by_blitz(cx: &mut TestAppContext) {
    let opened = open_inbox(cx).await;
    let reader = reader(cx, &opened.inbox);
    assert!(cx.update(|cx| reader.read(cx).shows_page()));
}

fn page_and_body_widths(cx: &mut TestAppContext, window: AnyWindowHandle) -> (f32, f32) {
    cx.update_window(window, |_, window, _| {
        let page = window.find(("page", NEWEST_NEWSLETTER)).bounds().size.width;
        let body = window
            .find(("message-content", NEWEST_NEWSLETTER))
            .bounds()
            .size
            .width;
        (f32::from(page), f32::from(body).floor())
    })
    .unwrap()
}

#[gpui_kit::test]
async fn the_page_is_rendered_at_the_reader_width_and_again_when_it_changes(cx: &mut TestAppContext) {
    let opened = open_inbox(cx).await;
    let window = opened.window;
    let (wide_page, wide_body) = page_and_body_widths(cx, window);
    cx.simulate_window_resize(window, size(px(1000.), px(800.)));
    settle(cx, window);
    let (narrow_page, narrow_body) = page_and_body_widths(cx, window);
    assert_eq!(
        (wide_page, narrow_page, narrow_page < wide_page),
        (wide_body, narrow_body, true)
    );
}

#[gpui_kit::test]
async fn clicking_a_link_opens_it_in_the_browser(cx: &mut TestAppContext) {
    let opened = open_inbox(cx).await;
    cx.update_window(opened.window, |_, window, cx| window.click(("link", 0usize), cx))
        .unwrap();
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://click.example-news.com/?u=1&id=abc")
    );
}

#[gpui_kit::test]
async fn the_body_scrolls(cx: &mut TestAppContext) {
    let opened = open_inbox(cx).await;
    let window = opened.window;
    press(cx, window, "j");
    settle(cx, window);
    let link_top = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, _| {
            window.find(("link", 0usize)).bounds().origin.y
        })
        .unwrap()
    };
    let before = link_top(cx);
    cx.update_window(window, |_, window, cx| {
        window.scroll(
            ("link", 0usize),
            ScrollDelta::Pixels(point(px(0.), px(-300.))),
            cx,
        )
    })
    .unwrap();
    settle(cx, window);
    assert!(link_top(cx) < before, "{before:?}");
}

#[gpui_kit::test]
async fn pressing_v_switches_to_the_simplified_text_and_back(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    let reader = reader(cx, inbox);
    press(cx, *window, "v");
    let simplified = cx.update(|cx| reader.read(cx).view());
    press(cx, *window, "v");
    settle(cx, *window);
    let original = cx.update(|cx| (reader.read(cx).view(), reader.read(cx).shows_page()));
    assert_eq!(
        (simplified, original),
        (BodyView::Simplified, (BodyView::Original, true))
    );
}

#[gpui_kit::test]
async fn the_simplified_text_is_shown_as_markdown(cx: &mut TestAppContext) {
    let opened = open_inbox(cx).await;
    press(cx, opened.window, "v");
    settle(cx, opened.window);
    let markdown = cx
        .update_window(opened.window, |_, window, _| {
            window.try_find(("simplified-text", NEWEST_NEWSLETTER))
        })
        .unwrap();
    assert!(markdown.is_some());
}

#[gpui_kit::test]
async fn pressing_i_does_nothing_while_the_remote_bar_is_hidden(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    let reader = reader(cx, inbox);
    press(cx, *window, "v");
    press(cx, *window, "i");
    press(cx, *window, "v");
    assert_eq!(cx.update(|cx| reader.read(cx).remote()), Remote::Blocked);
}

#[gpui_kit::test]
async fn a_plain_text_message_shows_its_text(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    press(cx, *window, "j");
    press(cx, *window, "j");
    press(cx, *window, "j");
    press(cx, *window, "j");
    press(cx, *window, "j");
    settle(cx, *window);
    let reader = reader(cx, inbox);
    let text = cx.update_window(*window, |_, window, _| {
        window.try_find(("plain-text", NEWEST_GENERATED))
    });
    assert_eq!(
        (text.unwrap().is_some(), cx.update(|cx| reader.read(cx).notice())),
        (true, None)
    );
}

#[gpui_kit::test]
async fn pressing_e_moves_the_selected_thread_to_the_archive(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    let (inbox_id, archive) = (
        mailbox(cx, inbox, MailboxRole::Inbox),
        mailbox(cx, inbox, MailboxRole::Archive),
    );
    let newest = rows(cx, inbox, inbox_id)[0].subject.clone();
    let before = cx.update(|cx| inbox.read(cx).row_count(cx));
    press(cx, *window, "e");
    let after = cx.update(|cx| inbox.read(cx).row_count(cx));
    let archived: Vec<_> = rows(cx, inbox, archive)
        .into_iter()
        .map(|row| row.subject)
        .collect();
    assert_eq!(
        (after, archived, selected_row(cx, inbox)),
        (before - 1, vec![newest], Some(0))
    );
}

#[gpui_kit::test]
async fn pressing_hash_moves_the_selected_thread_to_the_trash(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    let trash = mailbox(cx, inbox, MailboxRole::Trash);
    press(cx, *window, "#");
    assert_eq!(rows(cx, inbox, trash).len(), 1);
}

#[gpui_kit::test]
async fn pressing_s_flags_the_thread_and_again_unflags_it(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    let inbox_id = mailbox(cx, inbox, MailboxRole::Inbox);
    press(cx, *window, "s");
    let flagged = rows(cx, inbox, inbox_id)[0].flagged;
    press(cx, *window, "s");
    let unflagged = rows(cx, inbox, inbox_id)[0].flagged;
    assert_eq!((flagged, unflagged), (true, false));
}

#[gpui_kit::test]
async fn pressing_u_marks_the_thread_read_and_again_unread(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    let inbox_id = mailbox(cx, inbox, MailboxRole::Inbox);
    let unread = rows(cx, inbox, inbox_id)[0].unread;
    press(cx, *window, "u");
    let read = rows(cx, inbox, inbox_id)[0].unread;
    press(cx, *window, "u");
    let unread_again = rows(cx, inbox, inbox_id)[0].unread;
    assert_eq!((unread, read, unread_again), (true, false, true));
}

/// The demo account with its generated messages, then a second one with only the newsletters.
async fn open_two_accounts(cx: &mut TestAppContext) -> Opened {
    open_with(cx, |store| {
        app::demo::seed(store, GENERATED).unwrap();
        app::demo::seed(store, 0).unwrap();
    })
    .await
}

/// The tree item of `account`'s `mailbox` in the sidebar, and the id of its row, which the sidebar
/// names after the row's own id and its menu.
fn sidebar_item(window: &Window, account: &str, mailbox: &str) -> (ElementId, ElementSnapshot) {
    let own = ElementId::Name(format!("{account}/{mailbox}").into());
    window
        .find_all("sidebar-item")
        .into_iter()
        .find_map(|item| {
            let row = item
                .path()
                .iter()
                .find(|id| matches!(id, ElementId::NamedChild(named, _) if **named == own))?
                .clone();
            Some((row, item))
        })
        .unwrap_or_else(|| panic!("no sidebar row {own}"))
}

/// The sidebar row of `account`'s `mailbox`: the label of the group it is listed under, the name
/// read aloud for it, and whether it is the active row.
fn sidebar_row(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    account: &str,
    mailbox: &str,
) -> (String, String, bool) {
    cx.update_window(window, |_, window, _| {
        let (_, row) = sidebar_item(window, account, mailbox);
        let group = window
            .find_all_by_role(Role::Group)
            .into_iter()
            .filter(|group| group.label().is_some() && row.path().starts_with(group.path()))
            .max_by_key(|group| group.path().len());
        (
            group
                .and_then(|group| group.label().map(str::to_owned))
                .unwrap_or_default(),
            row.label().unwrap_or_default().to_owned(),
            row.selected() == Some(true),
        )
    })
    .unwrap()
}

fn sidebar_entry(group: &str, label: &str, active: bool) -> (String, String, bool) {
    (group.to_owned(), label.to_owned(), active)
}

#[gpui_kit::test]
async fn the_sidebar_lists_each_accounts_mailboxes_under_its_address_with_their_unread_counts(
    cx: &mut TestAppContext,
) {
    let opened = open_two_accounts(cx).await;
    let window = opened.window;
    let listed = [
        sidebar_row(cx, window, "demo1@example.org", "Inbox"),
        sidebar_row(cx, window, "demo1@example.org", "Archive"),
        sidebar_row(cx, window, "demo2@example.org", "Inbox"),
    ];
    assert_eq!(
        listed,
        [
            sidebar_entry("demo1@example.org", "Inbox, 12 unread", true),
            sidebar_entry("demo1@example.org", "Archive", false),
            sidebar_entry("demo2@example.org", "Inbox, 5 unread", false),
        ]
    );
}

/// Clicks `account`'s `mailbox` in the sidebar; the mailbox listed then, its number of threads, and
/// whether the second account's Inbox row is the active one.
fn click_mailbox(
    cx: &mut TestAppContext,
    opened: &Opened,
    account: &str,
    mailbox: &str,
) -> ((Option<MailboxId>, usize), bool) {
    cx.update_window(opened.window, |_, window, cx| {
        let (row, _) = sidebar_item(window, account, mailbox);
        window.click(row, cx)
    })
    .unwrap();
    settle(cx, opened.window);
    let inbox = &opened.inbox;
    let listed = cx.update(|cx| (inbox.read(cx).current_mailbox(), inbox.read(cx).row_count(cx)));
    (
        listed,
        sidebar_row(cx, opened.window, "demo2@example.org", "Inbox").2,
    )
}

#[gpui_kit::test]
async fn clicking_a_mailbox_in_the_sidebar_lists_its_threads(cx: &mut TestAppContext) {
    let opened = &open_two_accounts(cx).await;
    let (second_inbox, archive) = (
        account_mailbox(cx, &opened.inbox, 1, MailboxRole::Inbox),
        account_mailbox(cx, &opened.inbox, 0, MailboxRole::Archive),
    );
    let newsletters = click_mailbox(cx, opened, "demo2@example.org", "Inbox");
    let archived = click_mailbox(cx, opened, "demo1@example.org", "Archive");
    assert_eq!(
        (newsletters, archived),
        (((Some(second_inbox), 5), true), ((Some(archive), 0), false))
    );
}

/// The demo account with `messages`, unread, in its Inbox, newer than the demo's own.
fn seed_with(store: &mut Store, messages: Vec<(u32, Envelope)>) -> Vec<MessageId> {
    let account = app::demo::seed(store, 0).unwrap();
    let (inbox, _) = store
        .mailboxes(account)
        .unwrap()
        .into_iter()
        .find(|(_, mailbox)| mailbox.role == Some(MailboxRole::Inbox))
        .unwrap();
    store.add_messages(inbox, &unread(messages)).unwrap()
}

fn unread(messages: Vec<(u32, Envelope)>) -> Vec<MessageSummary> {
    messages
        .into_iter()
        .map(|(uid, envelope)| MessageSummary {
            uid: Uid::new(uid).unwrap(),
            flags: Flags::default(),
            envelope,
            modseq: None,
        })
        .collect()
}

/// Changes the store as a sync does while the window is open, `change` getting the first
/// account's Inbox.
fn sync(cx: &mut TestAppContext, opened: &Opened, change: impl FnOnce(&mut Store, MailboxId)) {
    let inbox_id = mailbox(cx, &opened.inbox, MailboxRole::Inbox);
    let profile = Profile::scratch(opened.directory.path());
    let mut store = Store::open(&profile.database, &profile.key).unwrap();
    change(&mut store, inbox_id);
    let mail = cx.update(|cx| opened.inbox.read(cx).mail().clone());
    mail.update(cx, |_, cx| cx.emit(MailEvent::Changed));
    settle(cx, opened.window);
}

fn envelope(subject: &str, date: SystemTime) -> Envelope {
    Envelope {
        from: vec![Address {
            name: None,
            email: "news@example.org".into(),
        }],
        subject: Some(subject.into()),
        date: Some(date),
        ..Envelope::default()
    }
}

fn shown_uid(cx: &mut TestAppContext, inbox: &Entity<Inbox>) -> Option<u32> {
    let reader = reader(cx, inbox);
    cx.update(|cx| reader.read(cx).key().map(|key| key.uid.get()))
}

fn seen(cx: &mut TestAppContext, inbox: &Entity<Inbox>, message: MessageId) -> bool {
    cx.update(|cx| {
        let store = inbox.read(cx).mail().read(cx).store();
        store.message(message).unwrap().unwrap().flags.seen
    })
}

#[gpui_kit::test]
async fn opening_a_thread_marks_only_the_message_shown_read_and_lists_the_others(cx: &mut TestAppContext) {
    let (Opened { window, inbox, .. }, question, answer) = &open_thread(cx).await;
    let (question, answer) = (*question, *answer);
    press(cx, *window, "enter");
    settle(cx, *window);
    let opened = (
        shown_uid(cx, inbox),
        seen(cx, inbox, question),
        seen(cx, inbox, answer),
    );
    cx.update_window(*window, |_, window, cx| {
        window.click(("thread-message", question.0), cx)
    })
    .unwrap();
    cx.run_until_parked();
    let earlier = (shown_uid(cx, inbox), seen(cx, inbox, question));
    assert_eq!((opened, earlier), ((Some(101), false, true), (Some(100), true)));
}

/// The demo account with a thread of a question and its answer, newer than the demo's own mail,
/// with the answer shown; their stored ids.
async fn open_thread(cx: &mut TestAppContext) -> (Opened, MessageId, MessageId) {
    let now = SystemTime::now();
    let mut question = envelope("Lunch?", now);
    question.message_id = Some("lunch@example.org".into());
    let mut answer = envelope("Re: Lunch?", now + Duration::from_secs(60));
    answer.in_reply_to = Some("lunch@example.org".into());
    let mut thread = Vec::new();
    let opened = open_with(cx, |store| {
        thread = seed_with(store, vec![(100, question), (101, answer)]);
    })
    .await;
    (opened, thread[0], thread[1])
}

#[gpui_kit::test]
async fn pressing_p_and_n_open_the_previous_and_next_message_of_the_thread(cx: &mut TestAppContext) {
    let (Opened { window, inbox, .. }, question, _) = &open_thread(cx).await;
    let newest = shown_uid(cx, inbox);
    press(cx, *window, "p");
    let previous = (shown_uid(cx, inbox), seen(cx, inbox, *question));
    press(cx, *window, "p");
    let oldest_still = shown_uid(cx, inbox);
    press(cx, *window, "n");
    assert_eq!(
        (newest, previous, oldest_still, shown_uid(cx, inbox)),
        (Some(101), (Some(100), true), Some(100), Some(101))
    );
}

#[gpui_kit::test]
async fn the_command_palette_opens_the_previous_message_of_the_thread(cx: &mut TestAppContext) {
    let (Opened { window, inbox, .. }, _, _) = &open_thread(cx).await;
    press(cx, *window, PALETTE_KEY);
    cx.update_window(*window, |_, window, cx| window.input("Previous message", cx))
        .unwrap();
    cx.run_until_parked();
    press(cx, *window, "enter");
    settle(cx, *window);
    assert_eq!(shown_uid(cx, inbox), Some(100));
}

#[gpui_kit::test]
async fn a_notification_click_opens_its_message_in_its_mailbox_and_marks_it_read(cx: &mut TestAppContext) {
    let yesterday = SystemTime::now() - Duration::from_secs(24 * 60 * 60);
    let mut question = envelope("Lunch?", yesterday);
    question.message_id = Some("lunch@example.org".into());
    let mut answer = envelope("Re: Lunch?", yesterday + Duration::from_secs(60));
    answer.in_reply_to = Some("lunch@example.org".into());
    let mut thread = Vec::new();
    let Opened { window, inbox, .. } = &open_with(cx, |store| {
        thread = seed_with(store, vec![(100, question), (101, answer)]);
    })
    .await;
    let (question, answer) = (thread[0], thread[1]);
    let inbox_id = mailbox(cx, inbox, MailboxRole::Inbox);
    press(cx, *window, "/");
    cx.update_window(*window, |_, window, cx| window.input("Weekly", cx))
        .unwrap();
    cx.run_until_parked();
    let key = MailKey {
        account: AccountId(1),
        mailbox: inbox_id,
        uid: Uid::new(100).unwrap(),
    };
    cx.update_window(*window, |_, window, cx| {
        inbox.update(cx, |inbox, cx| inbox.open_message(key, window, cx))
    })
    .unwrap();
    settle(cx, *window);
    let listed = cx.update(|cx| (inbox.read(cx).current_mailbox(), inbox.read(cx).row_count(cx)));
    assert_eq!(
        (
            listed,
            selected_row(cx, inbox),
            shown_uid(cx, inbox),
            seen(cx, inbox, question),
            seen(cx, inbox, answer)
        ),
        ((Some(inbox_id), 6), Some(5), Some(100), true, false)
    );
}

#[gpui_kit::test]
async fn opening_a_message_with_enter_marks_it_read(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    let inbox_id = mailbox(cx, inbox, MailboxRole::Inbox);
    press(cx, *window, "enter");
    assert!(!rows(cx, inbox, inbox_id)[0].unread);
}

#[gpui_kit::test]
async fn searching_lists_the_matching_messages_as_you_type(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    let everything = cx.update(|cx| inbox.read(cx).row_count(cx));
    press(cx, *window, "/");
    cx.update_window(*window, |_, window, cx| window.input("dentist", cx))
        .unwrap();
    cx.run_until_parked();
    let found = cx.update(|cx| inbox.read(cx).row_count(cx));
    press(cx, *window, "escape");
    let cleared = cx.update(|cx| inbox.read(cx).row_count(cx));
    assert_eq!((found, cleared), (1, everything));
}

#[gpui_kit::test]
async fn a_search_selects_its_best_match_and_clearing_it_shows_that_thread_in_the_mailbox(
    cx: &mut TestAppContext,
) {
    let Opened { window, inbox, .. } = &open_with(cx, |store| {
        app::demo::seed(store, 200).unwrap();
    })
    .await;
    let inbox_id = mailbox(cx, inbox, MailboxRole::Inbox);
    for _ in 0..5 {
        press(cx, *window, "j");
    }
    press(cx, *window, "/");
    cx.update_window(*window, |_, window, cx| window.input("planning", cx))
        .unwrap();
    cx.run_until_parked();
    let several = (
        cx.update(|cx| inbox.read(cx).row_count(cx)) > 1,
        selected_row(cx, inbox),
    );
    cx.update_window(*window, |_, window, cx| window.input(" 54", cx))
        .unwrap();
    cx.run_until_parked();
    let one = (
        cx.update(|cx| inbox.read(cx).row_count(cx)),
        selected_row(cx, inbox),
    );
    press(cx, *window, "escape");
    settle(cx, *window);
    let listed = rows(cx, inbox, inbox_id);
    let thread = listed
        .iter()
        .position(|row| row.subject.as_deref() == Some("Notes from the planning call (54)"))
        .unwrap();
    let on_screen = cx
        .update_window(*window, |_, window, _| {
            window.try_find(("message", listed[thread].message.0)).is_some()
        })
        .unwrap();
    assert_eq!(
        (several, one, selected_row(cx, inbox), thread > 20, on_screen),
        ((true, Some(0)), (1, Some(0)), Some(thread), true, true)
    );
}

fn row_count(cx: &mut TestAppContext, inbox: &Entity<Inbox>) -> usize {
    cx.update(|cx| inbox.read(cx).row_count(cx))
}

fn type_text(cx: &mut TestAppContext, window: AnyWindowHandle, text: &str) {
    cx.update_window(window, |_, window, cx| window.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}

fn any_word_notice_shown(cx: &mut TestAppContext, window: AnyWindowHandle) -> bool {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.try_find("any-word-notice").is_some()
    })
    .unwrap()
}

#[gpui_kit::test]
async fn a_search_applies_its_operators(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    press(cx, *window, "/");
    type_text(cx, *window, "from:ada");
    let from_ada = row_count(cx, inbox);
    type_text(cx, *window, " is:unread");
    assert_eq!((from_ada, row_count(cx, inbox)), (2, 1));
}

#[gpui_kit::test]
async fn a_search_no_message_fully_matches_lists_those_with_any_word_and_says_so(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    press(cx, *window, "/");
    type_text(cx, *window, "dentist");
    let every_word = (row_count(cx, inbox), any_word_notice_shown(cx, *window));
    type_text(cx, *window, " shipped");
    let any_word = (row_count(cx, inbox), any_word_notice_shown(cx, *window));
    assert_eq!((every_word, any_word), ((1, false), (4, true)));
}

#[gpui_kit::test]
async fn the_button_under_a_search_that_finds_nothing_clears_it(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    let everything = row_count(cx, inbox);
    press(cx, *window, "/");
    type_text(cx, *window, "quarterly zebra");
    let found = row_count(cx, inbox);
    cx.update_window(*window, |_, window, cx| {
        window.render_frame(cx);
        window.click("clear-search", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!((found, row_count(cx, inbox)), (0, everything));
}

#[gpui_kit::test]
async fn enter_in_the_search_box_opens_the_first_result_and_marks_it_read(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    let inbox_id = mailbox(cx, inbox, MailboxRole::Inbox);
    let dentist = rows(cx, inbox, inbox_id)
        .into_iter()
        .find(|row| {
            row.subject
                .as_deref()
                .is_some_and(|subject| subject.contains("dentist"))
        })
        .unwrap()
        .message;
    press(cx, *window, "/");
    type_text(cx, *window, "dentist");
    let before = seen(cx, inbox, dentist);
    press(cx, *window, "enter");
    assert_eq!(
        (before, seen(cx, inbox, dentist), selected_row(cx, inbox)),
        (false, true, Some(0))
    );
}

/// What an `is:unread` search finds, in its order: each message's id and UID.
fn unread_messages(cx: &mut TestAppContext, inbox: &Entity<Inbox>) -> Vec<(MessageId, Option<u32>)> {
    cx.update(|cx| {
        let store = inbox.read(cx).mail().read(cx).store();
        let found = store
            .search(&Query::parse("is:unread"), Order::Relevance, SEARCH_RESULTS)
            .unwrap();
        found
            .messages
            .into_iter()
            .map(|message| (message.id, message.uid.map(Uid::get)))
            .collect()
    })
}

#[gpui_kit::test]
async fn the_first_result_an_unread_search_opens_stays_listed_and_shown_once_read(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    let unread = unread_messages(cx, inbox);
    press(cx, *window, "/");
    type_text(cx, *window, "is:unread");
    press(cx, *window, "enter");
    settle(cx, *window);
    assert_eq!(
        (
            shown_uid(cx, inbox),
            selected_row(cx, inbox),
            seen(cx, inbox, unread[0].0),
            row_count(cx, inbox)
        ),
        (unread[0].1, Some(0), true, unread.len())
    );
}

#[gpui_kit::test]
async fn stepping_down_an_unread_search_keeps_each_message_read_in_its_place(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    let unread = unread_messages(cx, inbox);
    press(cx, *window, "/");
    type_text(cx, *window, "is:unread");
    press(cx, *window, "enter");
    settle(cx, *window);
    press(cx, *window, "j");
    cx.executor().advance_clock(Duration::from_millis(500));
    settle(cx, *window);
    let second = (
        shown_uid(cx, inbox),
        selected_row(cx, inbox),
        seen(cx, inbox, unread[1].0),
    );
    press(cx, *window, "j");
    let third = (
        shown_uid(cx, inbox),
        selected_row(cx, inbox),
        seen(cx, inbox, unread[2].0),
    );
    assert_eq!(
        (second, third, row_count(cx, inbox)),
        (
            (unread[1].1, Some(1), true),
            (unread[2].1, Some(2), false),
            unread.len()
        )
    );
}

#[gpui_kit::test]
async fn an_unread_search_left_open_lists_no_more_than_it_finds_as_unread_mail_arrives(
    cx: &mut TestAppContext,
) {
    let opened = &open_inbox(cx).await;
    press(cx, opened.window, "/");
    type_text(cx, opened.window, "is:unread");
    let later = SystemTime::now() + Duration::from_secs(3600);
    for batch in 0..3 {
        let arriving = (0..100)
            .map(|index| {
                let uid = 1000 + batch * 100 + index;
                let date = later + Duration::from_secs(uid.into());
                (uid, envelope(&format!("Arrival {uid}"), date))
            })
            .collect();
        sync(cx, opened, |store, inbox| {
            store.add_messages(inbox, &unread(arriving)).unwrap();
        });
    }
    assert_eq!(row_count(cx, &opened.inbox), SEARCH_RESULTS);
}

#[gpui_kit::test]
async fn a_message_below_the_selection_read_elsewhere_leaves_an_unread_search(cx: &mut TestAppContext) {
    let now = SystemTime::now();
    let opened = &open_with(cx, |store| {
        seed_with(
            store,
            vec![
                (100, envelope("One", now + Duration::from_secs(60))),
                (101, envelope("Two", now + Duration::from_secs(120))),
            ],
        );
    })
    .await;
    let Opened { window, inbox, .. } = opened;
    press(cx, *window, "/");
    type_text(cx, *window, "is:unread");
    let unread = (row_count(cx, inbox), shown_uid(cx, inbox));
    sync(cx, opened, |store, inbox| {
        let read = FlagUpdate {
            uid: Uid::new(100).unwrap(),
            flags: Flags {
                seen: true,
                ..Flags::default()
            },
            modseq: None,
        };
        store.update_flags(inbox, &[read]).unwrap();
    });
    assert_eq!(
        (row_count(cx, inbox), shown_uid(cx, inbox)),
        (unread.0 - 1, unread.1)
    );
}

#[gpui_kit::test]
async fn a_search_listing_any_word_lists_only_the_message_with_every_word_once_one_arrives(
    cx: &mut TestAppContext,
) {
    let opened = &open_inbox(cx).await;
    let Opened { window, inbox, .. } = opened;
    press(cx, *window, "/");
    type_text(cx, *window, "dentist shipped");
    let any_word = (row_count(cx, inbox), any_word_notice_shown(cx, *window));
    let both = envelope("The dentist shipped your retainer", SystemTime::now());
    sync(cx, opened, |store, inbox| {
        store.add_messages(inbox, &unread(vec![(1000, both)])).unwrap();
    });
    let every_word = (row_count(cx, inbox), any_word_notice_shown(cx, *window));
    assert_eq!((any_word, every_word), ((4, true), (1, false)));
}

#[gpui_kit::test]
async fn the_only_message_an_unread_search_fully_matches_stays_shown_once_read(cx: &mut TestAppContext) {
    let now = SystemTime::now();
    let Opened { window, inbox, .. } = &open_with(cx, |store| {
        seed_with(
            store,
            vec![
                (100, envelope("Dentist reminder", now + Duration::from_secs(60))),
                (101, envelope("Parcel shipped", now + Duration::from_secs(120))),
                (
                    102,
                    envelope("Dentist kit shipped", now + Duration::from_secs(180)),
                ),
            ],
        );
    })
    .await;
    press(cx, *window, "/");
    type_text(cx, *window, "is:unread dentist shipped");
    let every_word = row_count(cx, inbox);
    press(cx, *window, "enter");
    settle(cx, *window);
    assert_eq!(
        (
            every_word,
            shown_uid(cx, inbox),
            selected_row(cx, inbox),
            any_word_notice_shown(cx, *window)
        ),
        (1, Some(102), Some(0), true)
    );
}

#[gpui_kit::test]
async fn a_problem_on_the_server_is_shown_as_a_notification(cx: &mut TestAppContext) {
    let opened = open_inbox(cx).await;
    let mail = cx.update(|cx| opened.inbox.read(cx).mail().clone());
    let refused = "The server refused to move 1 message to Trash: protocol error: NO [OVERQUOTA]";
    mail.update(cx, |_, cx| cx.emit(MailEvent::Problem(refused.into())));
    let shown = cx
        .update_window(opened.window, |_, window, cx| window.notifications(cx).len())
        .unwrap();
    assert_eq!(shown, 1);
}

const PALETTE_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-k"
} else {
    "ctrl-k"
};

#[gpui_kit::test]
async fn the_command_palette_opens_with_its_key(cx: &mut TestAppContext) {
    let opened = open_inbox(cx).await;
    press(cx, opened.window, PALETTE_KEY);
    let open = cx
        .update_window(opened.window, |_, window, cx| window.has_active_dialog(cx))
        .unwrap();
    assert!(open);
}

#[gpui_kit::test]
async fn a_message_whose_body_is_not_downloaded_says_so_while_offline_until_it_arrives(
    cx: &mut TestAppContext,
) {
    let newest = envelope("Not downloaded yet", SystemTime::now() + Duration::from_secs(60));
    let mut added = Vec::new();
    let opened = open_with(cx, |store| added = seed_with(store, vec![(100, newest)])).await;
    let message = added[0];
    let reader = reader(cx, &opened.inbox);
    let offline = cx.update(|cx| reader.read(cx).notice());
    let profile = Profile::scratch(opened.directory.path());
    let mut store = Store::open(&profile.database, &profile.key).unwrap();
    store
        .save_body(message, b"Content-Type: text/plain\r\n\r\nHere at last.\r\n")
        .unwrap();
    let mail = cx.update(|cx| opened.inbox.read(cx).mail().clone());
    mail.update(cx, |_, cx| cx.emit(MailEvent::Body(message)));
    settle(cx, opened.window);
    let text = cx
        .update_window(opened.window, |_, window, _| {
            window.try_find(("plain-text", message.0)).is_some()
        })
        .unwrap();
    assert_eq!(
        (offline.as_deref(), cx.update(|cx| reader.read(cx).notice()), text),
        (Some("Not downloaded – you're offline."), None, true)
    );
}

#[gpui_kit::test]
async fn a_profile_without_accounts_opens_the_account_setup(cx: &mut TestAppContext) {
    let opened = open_with(cx, |_| {}).await;
    let setup = cx
        .update_window(opened.window, |_, window, _| window.try_find("add-account"))
        .unwrap();
    assert_eq!(
        (
            cx.update(|cx| opened.inbox.read(cx).setup().is_some()),
            setup.is_some()
        ),
        (true, true)
    );
}

fn focused(cx: &mut TestAppContext, window: AnyWindowHandle, id: (&'static str, u64)) -> Option<bool> {
    cx.update_window(window, |_, window, _| window.find(id).focused())
        .unwrap()
}

#[gpui_kit::test]
async fn enter_moves_the_focus_to_the_reader_and_escape_back_to_the_list(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    press(cx, *window, "enter");
    let reader_focused = focused(cx, *window, ("message-body", NEWEST_NEWSLETTER));
    press(cx, *window, "j");
    let row_in_reader = selected_row(cx, inbox);
    press(cx, *window, "escape");
    press(cx, *window, "j");
    assert_eq!(
        (reader_focused, row_in_reader, selected_row(cx, inbox)),
        (Some(true), Some(0), Some(1))
    );
}

fn first_link_top(cx: &mut TestAppContext, window: AnyWindowHandle) -> f32 {
    cx.update_window(window, |_, window, _| {
        f32::from(window.find(("link", 0usize)).bounds().top())
    })
    .unwrap()
}

/// How far each key scrolls the body, measured by the first link's move up the window.
fn scrolled_by_each(cx: &mut TestAppContext, window: AnyWindowHandle, keys: &[&str]) -> Vec<f32> {
    keys.iter()
        .map(|key| {
            let before = first_link_top(cx, window);
            press(cx, window, key);
            settle(cx, window);
            before - first_link_top(cx, window)
        })
        .collect()
}

#[gpui_kit::test]
async fn the_arrow_keys_scroll_the_reader_a_line_and_the_page_keys_a_page(cx: &mut TestAppContext) {
    let window = open_inbox(cx).await.window;
    press(cx, window, "j");
    settle(cx, window);
    press(cx, window, "enter");
    let moved = scrolled_by_each(
        cx,
        window,
        &["down", "up", "space", "shift-space", "pagedown", "pageup"],
    );
    let (line, page) = (moved[0], moved[2]);
    assert_eq!(
        (line > 0., page > line, moved),
        (true, true, vec![line, -line, page, -page, page, -page])
    );
}

#[gpui_kit::test]
async fn the_page_keys_scroll_a_plain_text_body(cx: &mut TestAppContext) {
    let mut added = Vec::new();
    let Opened { window, .. } = &open_with(cx, |store| {
        added = seed_with(
            store,
            vec![(100, envelope("Long", SystemTime::now() + Duration::from_secs(60)))],
        );
        let long = "A line of the message\r\n".repeat(400);
        let raw = format!("Content-Type: text/plain\r\n\r\n{long}");
        store.save_body(added[0], raw.as_bytes()).unwrap();
    })
    .await;
    press(cx, *window, "enter");
    settle(cx, *window);
    let text_top = |cx: &mut TestAppContext| {
        cx.update_window(*window, |_, window, _| {
            f32::from(window.find(("text-piece", 0usize)).bounds().top())
        })
        .unwrap()
    };
    let before = text_top(cx);
    press(cx, *window, "pagedown");
    settle(cx, *window);
    assert!(text_top(cx) < before);
}

#[gpui_kit::test]
async fn tab_and_shift_tab_move_through_the_links_and_enter_opens_one(cx: &mut TestAppContext) {
    let window = open_inbox(cx).await.window;
    press(cx, window, "enter");
    press(cx, window, "tab");
    let first = focused(cx, window, ("link", 0));
    press(cx, window, "tab");
    let second = focused(cx, window, ("link", 0));
    press(cx, window, "shift-tab");
    let back = focused(cx, window, ("link", 0));
    press(cx, window, "enter");
    assert_eq!(
        (first, second, back, cx.opened_url().as_deref()),
        (
            Some(true),
            Some(false),
            Some(true),
            Some("https://click.example-news.com/?u=1&id=abc")
        )
    );
}

#[gpui_kit::test]
async fn switching_to_simplified_text_from_a_link_keeps_the_keys_working(cx: &mut TestAppContext) {
    let Opened { window, inbox, .. } = &open_inbox(cx).await;
    press(cx, *window, "enter");
    press(cx, *window, "tab");
    let link_focused = focused(cx, *window, ("link", 0));
    press(cx, *window, "v");
    settle(cx, *window);
    let reader_focused = focused(cx, *window, ("message-body", NEWEST_NEWSLETTER));
    press(cx, *window, "escape");
    press(cx, *window, "j");
    assert_eq!(
        (link_focused, reader_focused, selected_row(cx, inbox)),
        (Some(true), Some(true), Some(1))
    );
}

#[gpui_kit::test]
async fn a_reply_that_arrives_leaves_the_message_being_read_on_screen(cx: &mut TestAppContext) {
    let (opened, _, _) = &open_thread(cx).await;
    let Opened {
        directory,
        window,
        inbox,
    } = opened;
    press(cx, *window, "enter");
    let inbox_id = mailbox(cx, inbox, MailboxRole::Inbox);
    let mut reply = envelope("Re: Lunch?", SystemTime::now() + Duration::from_secs(120));
    reply.in_reply_to = Some("lunch@example.org".into());
    let reply = MessageSummary {
        uid: Uid::new(102).unwrap(),
        flags: Flags::default(),
        envelope: reply,
        modseq: None,
    };
    let profile = Profile::scratch(directory.path());
    let mut store = Store::open(&profile.database, &profile.key).unwrap();
    let reply = store.add_messages(inbox_id, &[reply]).unwrap()[0];
    let mail = cx.update(|cx| inbox.read(cx).mail().clone());
    mail.update(cx, |_, cx| cx.emit(MailEvent::Changed));
    settle(cx, *window);
    let listed = cx
        .update_window(*window, |_, window, _| {
            window.try_find(("thread-message", reply.0)).is_some()
        })
        .unwrap();
    assert_eq!(
        (
            shown_uid(cx, inbox),
            rows(cx, inbox, inbox_id)[0].uid.map(Uid::get),
            listed
        ),
        (Some(101), Some(102), true)
    );
}

#[gpui_kit::test]
async fn moving_past_a_message_leaves_it_unread_and_the_one_stopped_on_is_marked_read(
    cx: &mut TestAppContext,
) {
    let now = SystemTime::now();
    let mut added = Vec::new();
    let Opened { window, inbox, .. } = &open_with(cx, |store| {
        added = seed_with(
            store,
            vec![
                (100, envelope("One", now + Duration::from_secs(60))),
                (101, envelope("Two", now + Duration::from_secs(120))),
                (102, envelope("Three", now + Duration::from_secs(180))),
            ],
        );
    })
    .await;
    press(cx, *window, "j");
    press(cx, *window, "j");
    cx.executor().advance_clock(Duration::from_secs(2));
    settle(cx, *window);
    let read: Vec<_> = added.iter().map(|message| seen(cx, inbox, *message)).collect();
    assert_eq!(read, [true, false, false]);
}
