//! Desktop integration (#22): a notification for new Inbox mail, the tray icon with the unread
//! count, and the app kept running in the tray when its window closes. The engine's [`Notifier`]
//! decides what to show; this module shows it.

#[cfg(target_os = "linux")]
mod linux;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use engine::{Alert, AlertId, AlertKind, InboxChange, MailKey, MailboxId, Notifier};
use gpui_kit::{App, AppContext as _, Global};

use crate::labels;

/// More notifications than this on screen close the oldest: each one holds a D-Bus connection.
const MAX_SHOWN: usize = 5;
const STATE_FILE: &str = "rust-mail/notifications";
/// The line the state file carries when closing the window quits the app.
const QUIT_ON_CLOSE: &str = "keep-running 0";

/// What the tray and the notifications ask of the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Request {
    /// Bring up the Inbox, at this message when there is one.
    Open(Option<MailKey>),
    Quit,
    SetQuiet(bool),
    SetKeepRunning(bool),
    /// The notification server shows `AlertId` under this id.
    Shown(AlertId, u32),
    Closed(AlertId),
}

struct Desktop {
    notifier: Notifier,
    keep_running: bool,
    viewing: Option<MailboxId>,
    unread: usize,
    /// Hands the state file's text to the thread that writes it.
    saves: Option<async_channel::Sender<String>>,
    shown: BTreeMap<AlertId, u32>,
    requests: async_channel::Sender<Request>,
    #[cfg(target_os = "linux")]
    tray: Option<ksni::Handle<linux::Tray>>,
}

impl Global for Desktop {}

/// Starts the notifications and the tray. Call once, from `main`, after [`crate::init`]; the
/// headless driver and the tests leave it out, so they touch neither D-Bus nor the state file.
pub fn start(cx: &mut App) {
    let state_file = state_file();
    let saved = state_file
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default();
    let (notifier, recovered, keep_running) = load(&saved);
    let (requests, received) = async_channel::unbounded();
    cx.set_global(Desktop {
        notifier,
        keep_running,
        viewing: None,
        unread: 0,
        saves: state_file.map(|path| spawn_writer(path, cx)),
        shown: BTreeMap::new(),
        requests: requests.clone(),
        #[cfg(target_os = "linux")]
        tray: None,
    });
    cx.spawn(async move |cx| {
        while let Ok(request) = received.recv().await {
            cx.update(|cx| handle(request, cx));
        }
    })
    .detach();
    cx.on_app_quit(|cx| {
        let ids = cx.global_mut::<Desktop>().take_on_screen();
        async move {
            #[cfg(target_os = "linux")]
            if !ids.is_empty() {
                linux::close(ids).await;
            }
            #[cfg(not(target_os = "linux"))]
            let _ = ids;
        }
    })
    .detach();
    #[cfg(target_os = "linux")]
    linux::spawn_tray(requests, cx);
    show(recovered, cx);
}

/// Reports what sync changed in an Inbox, as [`engine::InboxChanges`] tells it: new mail
/// notifies, and mail read, moved or deleted anywhere withdraws its notification.
pub fn mail_changed(change: InboxChange, cx: &mut App) {
    let Some(desktop) = cx.try_global::<Desktop>() else {
        return;
    };
    let viewing = desktop.viewing.filter(|_| cx.active_window().is_some());
    match change {
        InboxChange::Arrived(mail) => {
            let alerts = cx.global_mut::<Desktop>().notifier.arrived(&mail, viewing);
            if !alerts.is_empty() {
                save(cx);
                show(alerts, cx);
            }
        }
        InboxChange::Gone(gone) => withdraw(&gone, cx),
    }
}

/// The user read `key` in this app.
pub fn read(key: MailKey, cx: &mut App) {
    withdraw(&[key], cx);
}

/// The mailbox whose list is on screen; its new mail doesn't notify while a window has focus.
pub fn set_viewing(mailbox: Option<MailboxId>, cx: &mut App) {
    if cx.has_global::<Desktop>() {
        cx.global_mut::<Desktop>().viewing = mailbox;
    }
}

/// The unread count the tray shows.
pub fn set_unread(count: usize, cx: &mut App) {
    if cx
        .try_global::<Desktop>()
        .is_some_and(|desktop| desktop.unread != count)
    {
        cx.global_mut::<Desktop>().unread = count;
        update_tray(cx);
    }
}

/// Whether closing the last window leaves the app running in the tray.
pub fn keeps_running(cx: &App) -> bool {
    cx.try_global::<Desktop>()
        .is_some_and(|desktop| desktop.keep_running && desktop.has_tray())
}

impl Desktop {
    #[cfg(target_os = "linux")]
    fn has_tray(&self) -> bool {
        self.tray.is_some()
    }

    #[cfg(not(target_os = "linux"))]
    fn has_tray(&self) -> bool {
        false
    }

    /// Records that the server shows `alert` under `id`. Returns the ids to close: this one when
    /// its mail went while it was on its way, else the oldest beyond [`MAX_SHOWN`].
    fn record_shown(&mut self, alert: AlertId, id: u32) -> Vec<u32> {
        if !self.notifier.shown(alert) {
            return vec![id];
        }
        self.shown.insert(alert, id);
        let excess = self.shown.len().saturating_sub(MAX_SHOWN);
        (0..excess)
            .filter_map(|_| self.shown.pop_first())
            .map(|(_, id)| id)
            .collect()
    }

    /// The ids of the notifications on screen, which the app closes as it quits: the threads
    /// that wait for their clicks, and the ids that withdraw them, end with the process.
    fn take_on_screen(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.shown).into_values().collect()
    }
}

fn handle(request: Request, cx: &mut App) {
    match request {
        Request::Open(key) => crate::open_inbox(key, cx),
        Request::Quit => cx.quit(),
        Request::SetQuiet(quiet) => {
            cx.global_mut::<Desktop>().notifier.quiet = quiet;
            save(cx);
            update_tray(cx);
        }
        Request::SetKeepRunning(keep_running) => {
            cx.global_mut::<Desktop>().keep_running = keep_running;
            save(cx);
            update_tray(cx);
        }
        Request::Shown(alert, id) => {
            let unwanted = cx.global_mut::<Desktop>().record_shown(alert, id);
            save(cx);
            close(unwanted, cx);
        }
        Request::Closed(alert) => {
            cx.global_mut::<Desktop>().shown.remove(&alert);
        }
    }
}

fn withdraw(gone: &[MailKey], cx: &mut App) {
    if !cx.has_global::<Desktop>() {
        return;
    }
    let desktop = cx.global_mut::<Desktop>();
    let withdrawn = desktop.notifier.withdraw(gone);
    if withdrawn.is_empty() {
        return;
    }
    let ids = withdrawn
        .iter()
        .filter_map(|alert| desktop.shown.remove(alert))
        .collect();
    save(cx);
    close(ids, cx);
}

fn show(alerts: Vec<Alert>, cx: &mut App) {
    #[cfg(target_os = "linux")]
    {
        let requests = cx.global::<Desktop>().requests.clone();
        for alert in alerts {
            linux::show(alert, requests.clone());
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (alerts, cx);
}

fn close(ids: Vec<u32>, cx: &mut App) {
    #[cfg(target_os = "linux")]
    if !ids.is_empty() {
        cx.background_spawn(linux::close(ids)).detach();
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (ids, cx);
}

fn update_tray(cx: &mut App) {
    #[cfg(target_os = "linux")]
    {
        let desktop = cx.global::<Desktop>();
        if let Some(tray) = desktop.tray.clone() {
            let state = linux::TrayState {
                unread: desktop.unread,
                quiet: desktop.notifier.quiet,
                keep_running: desktop.keep_running,
            };
            cx.background_spawn(async move { tray.update(|tray| tray.state = state).await })
                .detach();
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cx;
}

fn save(cx: &App) {
    let desktop = cx.global::<Desktop>();
    if let Some(saves) = &desktop.saves {
        let _ = saves.try_send(state(&desktop.notifier, desktop.keep_running));
    }
}

fn state(notifier: &Notifier, keep_running: bool) -> String {
    let mut text = notifier.save();
    if !keep_running {
        text += QUIT_ON_CLOSE;
        text.push('\n');
    }
    text
}

/// Reads what [`state`] wrote. The notifier skips the keep-running line as one it doesn't know.
fn load(text: &str) -> (Notifier, Vec<Alert>, bool) {
    let (notifier, recovered) = Notifier::load(text);
    let keep_running = !text.lines().any(|line| line == QUIT_ON_CLOSE);
    (notifier, recovered, keep_running)
}

/// Writes each state sent to it to `path`, off the UI thread and in order; a state that a newer
/// one overtook before its turn is skipped.
fn spawn_writer(path: PathBuf, cx: &App) -> async_channel::Sender<String> {
    let (saves, received) = async_channel::unbounded::<String>();
    cx.background_spawn(async move {
        while let Ok(mut text) = received.recv().await {
            while let Ok(newer) = received.try_recv() {
                text = newer;
            }
            if let Err(error) = write_replacing(&path, &text) {
                log::warn!("can't save the notification queue to {}: {error}", path.display());
            }
        }
    })
    .detach();
    saves
}

/// Writes a sibling file and renames it over `path`, so a crash leaves the old state or the new.
fn write_replacing(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let written = path.with_extension("new");
    std::fs::write(&written, text)?;
    std::fs::rename(written, path)
}

/// `$XDG_STATE_HOME/rust-mail/notifications`, by default under `~/.local/state`.
fn state_file() -> Option<PathBuf> {
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::home_dir().map(|home| home.join(".local/state")))?;
    Some(state_home.join(STATE_FILE))
}

/// The title and body of `alert`'s notification.
fn text(alert: &Alert) -> (String, String) {
    match &alert.kind {
        AlertKind::Message {
            from,
            subject,
            encrypted,
            ..
        } => {
            let body = if *encrypted {
                "Encrypted message".into()
            } else {
                labels::subject(subject.as_deref())
            };
            (labels::sender(from.as_ref()), body)
        }
        AlertKind::Summary { count, .. } => (format!("{count} new messages"), "rust-mail".into()),
    }
}

/// The message a click on `alert` opens; `None` opens the Inbox.
fn target(alert: &Alert) -> Option<MailKey> {
    match alert.kind {
        AlertKind::Message { key, .. } => Some(key),
        AlertKind::Summary { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use engine::{AccountId, Address, NewMail, Uid};

    use super::*;

    fn message(from: Option<Address>, subject: Option<&str>, encrypted: bool) -> Alert {
        Alert {
            id: AlertId(1),
            kind: AlertKind::Message {
                key: MailKey {
                    account: AccountId(1),
                    mailbox: MailboxId(1),
                    uid: Uid::new(1).unwrap(),
                },
                from,
                subject: subject.map(Into::into),
                encrypted,
            },
            sound: false,
        }
    }

    fn grace(name: Option<&str>) -> Option<Address> {
        Some(Address {
            name: name.map(Into::into),
            email: "grace@example.org".into(),
        })
    }

    #[test]
    fn a_message_shows_its_sender_name_and_subject() {
        let alert = message(grace(Some("Grace Hopper")), Some("Lunch?"), false);
        assert_eq!(text(&alert), ("Grace Hopper".into(), "Lunch?".into()));
    }

    #[test]
    fn a_sender_without_a_name_shows_the_address() {
        let alert = message(grace(None), Some("Lunch?"), false);
        assert_eq!(text(&alert).0, "grace@example.org");
    }

    #[test]
    fn an_encrypted_message_says_so_instead_of_a_subject() {
        let alert = message(grace(None), None, true);
        assert_eq!(text(&alert).1, "Encrypted message");
    }

    #[test]
    fn closing_the_window_quits_after_a_restart_once_keep_running_is_off() {
        let (_, _, keep_running) = load(&state(&Notifier::default(), false));
        assert!(!keep_running);
    }

    #[test]
    fn keep_running_is_on_by_default_and_survives_a_restart() {
        assert!(load("").2);
        assert!(load(&state(&Notifier::default(), true)).2);
    }

    #[test]
    fn the_keep_running_setting_leaves_the_queue_readable() {
        let mut notifier = Notifier::default();
        notifier.quiet = true;
        assert!(load(&state(&notifier, false)).0.quiet);
    }

    #[test]
    fn the_state_file_is_replaced_whole_in_a_new_directory() {
        let dir = std::env::temp_dir().join(format!("rust-mail-desktop-{}", std::process::id()));
        let path = dir.join("state/notifications");
        write_replacing(&path, "old").unwrap();
        write_replacing(&path, "new").unwrap();
        let entries = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!((text.as_str(), entries), ("new", 1));
    }

    fn desktop() -> Desktop {
        Desktop {
            notifier: Notifier::default(),
            keep_running: true,
            viewing: None,
            unread: 0,
            saves: None,
            shown: BTreeMap::new(),
            requests: async_channel::unbounded().0,
            #[cfg(target_os = "linux")]
            tray: None,
        }
    }

    fn new_mail(uid: u32) -> NewMail {
        NewMail {
            key: MailKey {
                account: AccountId(1),
                mailbox: MailboxId(1),
                uid: Uid::new(uid).unwrap(),
            },
            from: grace(None),
            subject: Some("Lunch?".into()),
            seen: false,
        }
    }

    #[test]
    fn quitting_closes_every_notification_the_server_shows() {
        let mut desktop = desktop();
        let alerts = desktop.notifier.arrived(&[new_mail(1), new_mail(2)], None);
        let unwanted: Vec<u32> = alerts
            .iter()
            .zip([7, 9])
            .flat_map(|(alert, id)| desktop.record_shown(alert.id, id))
            .collect();
        assert!(unwanted.is_empty());
        assert_eq!(desktop.take_on_screen(), [7, 9]);
        assert!(desktop.take_on_screen().is_empty());
    }

    #[test]
    fn a_notification_whose_mail_went_on_its_way_is_closed_at_once() {
        let mut desktop = desktop();
        let alerts = desktop.notifier.arrived(&[new_mail(1)], None);
        desktop.notifier.withdraw(&[new_mail(1).key]);
        assert_eq!(desktop.record_shown(alerts[0].id, 7), [7]);
        assert!(desktop.take_on_screen().is_empty());
    }

    #[gpui_kit::test]
    async fn the_tray_count_follows_the_unread_inbox_mail_in_the_store(cx: &mut gpui_kit::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::Profile::scratch(directory.path());
        let mail = cx.update(|cx| {
            cx.set_global(desktop());
            let mail = crate::Mail::open(profile, cx).unwrap();
            crate::keep_mail(mail.clone(), cx);
            mail
        });
        let unread = |cx: &mut gpui_kit::TestAppContext| cx.update(|cx| cx.global::<Desktop>().unread);
        let mut counts = vec![unread(cx)];
        for _ in 0..2 {
            mail.update(cx, |mail, cx| {
                crate::demo::seed(mail.store_mut(), 0).unwrap();
                mail.reload(cx);
            });
            counts.push(unread(cx));
        }
        let newsletters = crate::demo::NEWSLETTERS.len();
        assert_eq!(counts, [0, newsletters, 2 * newsletters]);
    }

    #[gpui_kit::test]
    async fn mail_read_elsewhere_withdraws_its_notification(cx: &mut gpui_kit::TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::Profile::scratch(directory.path());
        let (mail, alert) = cx.update(|cx| {
            cx.set_global(desktop());
            let mail = crate::Mail::open(profile, cx).unwrap();
            crate::keep_mail(mail.clone(), cx);
            let alerts = cx.global_mut::<Desktop>().notifier.arrived(&[new_mail(1)], None);
            (mail, alerts[0].id)
        });
        let gone = InboxChange::Gone(vec![new_mail(1).key]);
        mail.update(cx, |_, cx| cx.emit(crate::MailEvent::Inbox(gone)));
        let still_wanted = cx.update(|cx| cx.global_mut::<Desktop>().notifier.shown(alert));
        assert!(!still_wanted);
    }

    #[test]
    fn a_summary_counts_the_messages() {
        let alert = Alert {
            id: AlertId(1),
            kind: AlertKind::Summary {
                account: AccountId(1),
                count: 5,
            },
            sound: false,
        };
        assert_eq!(text(&alert).0, "5 new messages");
    }
}
