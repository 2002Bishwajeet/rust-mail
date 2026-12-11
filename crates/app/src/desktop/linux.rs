//! Notifications over the XDG notification service with notify-rust, and the tray icon over
//! StatusNotifierItem with ksni.

use async_channel::Sender;
use engine::Alert;
use gpui_kit::App;
use ksni::menu::{CheckmarkItem, MenuItem, StandardItem};
use ksni::{Category, ToolTip, TrayMethods as _};
use notify_rust::{Hint, Notification};

use super::{Desktop, Request, target, text, update_tray};

const APP_NAME: &str = "rust-mail";
const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
/// The click on a notification's body; a server reports it only when it was declared as an
/// action (Desktop Notifications Specification 1.2, "Actions").
const DEFAULT_ACTION: &str = "default";

/// Shows `alert` from a thread of its own, which waits for a click until the notification closes.
pub(super) fn show(alert: Alert, requests: Sender<Request>) {
    let (title, body) = text(&alert);
    let opens = target(&alert);
    let mut notification = Notification::new();
    notification
        .appname(APP_NAME)
        .summary(&title)
        .body(&body)
        .icon("mail-unread")
        .action(DEFAULT_ACTION, "Open")
        .hint(Hint::Category("email.arrived".into()))
        .hint(if alert.sound {
            Hint::SoundName("message-new-email".into())
        } else {
            Hint::SuppressSound(true)
        });
    let spawned = std::thread::Builder::new()
        .name("notification".into())
        .spawn(move || match notification.show() {
            Ok(shown) => {
                let _ = requests.send_blocking(Request::Shown(alert.id, shown.id()));
                shown.wait_for_action(|action| {
                    if action == DEFAULT_ACTION {
                        let _ = requests.send_blocking(Request::Open(opens));
                    }
                });
                let _ = requests.send_blocking(Request::Closed(alert.id));
            }
            Err(error) => log::warn!("can't show a notification: {error}"),
        });
    if let Err(error) = spawned {
        log::warn!("can't start a notification thread: {error}");
    }
}

/// Closes the notifications the server shows under `ids`.
pub(super) async fn close(ids: Vec<u32>) {
    let connection = match zbus::Connection::session().await {
        Ok(connection) => connection,
        Err(error) => return log::warn!("can't reach the session bus: {error}"),
    };
    for id in ids {
        let closed = connection
            .call_method(
                Some(NOTIFICATIONS),
                NOTIFICATIONS_PATH,
                Some(NOTIFICATIONS),
                "CloseNotification",
                &(id,),
            )
            .await;
        if let Err(error) = closed {
            log::warn!("can't close notification {id}: {error}");
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct TrayState {
    pub(super) unread: usize,
    pub(super) quiet: bool,
    pub(super) keep_running: bool,
}

/// The tray icon: the unread count, and a menu to open the app, mute it, or quit.
pub(super) struct Tray {
    requests: Sender<Request>,
    pub(super) state: TrayState,
}

/// Registers the tray icon. Without a StatusNotifierItem host (GNOME without the AppIndicator
/// extension, for one) there is no tray, and closing the window quits.
pub(super) fn spawn_tray(requests: Sender<Request>, cx: &mut App) {
    let tray = Tray {
        requests,
        state: TrayState::default(),
    };
    cx.spawn(async move |cx| match tray.spawn().await {
        Ok(handle) => cx.update(|cx| {
            cx.global_mut::<Desktop>().tray = Some(handle);
            update_tray(cx);
        }),
        Err(error) => log::warn!("no tray icon: {error}"),
    })
    .detach();
}

impl Tray {
    fn request(&self, request: Request) {
        let _ = self.requests.send_blocking(request);
    }
}

// Adapted from Aviary's `src/tray.rs` (Apache-2.0), see THIRD_PARTY_NOTICES.md.
impl ksni::Tray for Tray {
    fn id(&self) -> String {
        APP_NAME.into()
    }

    fn title(&self) -> String {
        match self.state.unread {
            0 => APP_NAME.into(),
            unread => format!("{APP_NAME} ({unread} unread)"),
        }
    }

    fn category(&self) -> Category {
        Category::Communications
    }

    fn icon_name(&self) -> String {
        if self.state.unread > 0 {
            "mail-unread"
        } else {
            "mail-read"
        }
        .into()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: APP_NAME.into(),
            description: unread_label(self.state.unread),
            ..ToolTip::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.request(Request::Open(None));
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: "Open rust-mail".into(),
                activate: Box::new(|tray: &mut Self| tray.request(Request::Open(None))),
                ..StandardItem::default()
            }
            .into(),
            MenuItem::Separator,
            CheckmarkItem {
                label: "Do not disturb".into(),
                checked: self.state.quiet,
                activate: Box::new(|tray: &mut Self| tray.request(Request::SetQuiet(!tray.state.quiet))),
                ..CheckmarkItem::default()
            }
            .into(),
            CheckmarkItem {
                label: "Keep running when closed".into(),
                checked: self.state.keep_running,
                activate: Box::new(|tray: &mut Self| {
                    tray.request(Request::SetKeepRunning(!tray.state.keep_running));
                }),
                ..CheckmarkItem::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|tray: &mut Self| tray.request(Request::Quit)),
                ..StandardItem::default()
            }
            .into(),
        ]
    }
}

fn unread_label(unread: usize) -> String {
    match unread {
        0 => "No unread mail".into(),
        1 => "1 unread message".into(),
        unread => format!("{unread} unread messages"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tooltip_counts_unread_mail() {
        let labels: Vec<String> = [0, 1, 42].into_iter().map(unread_label).collect();
        assert_eq!(
            labels,
            ["No unread mail", "1 unread message", "42 unread messages"]
        );
    }
}
