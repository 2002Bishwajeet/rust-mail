//! The rust-mail desktop app, built on GPUI Kit (ADR-0001).

mod assets;
pub mod components;
pub mod desktop;
#[cfg(feature = "driver")]
pub mod driver;
#[cfg(any(debug_assertions, feature = "driver"))]
pub mod gallery;
mod inbox;
mod messages;
mod reader;
pub mod theme;

use engine::MailKey;
use gpui_kit::component::Theme;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Global, TaskExt as _, TitlebarOptions, WeakEntity,
    WindowBounds, WindowOptions,
};

pub use assets::AppAssets;
pub use inbox::Inbox;
pub use mail_render::Remote;
pub use reader::{BodyView, Reader, ToggleRemoteContent, ToggleSimplified};

/// Installs the product theme and binds the app's keys. Call once after `gpui_kit::init`.
pub fn init(cx: &mut App) {
    theme::init(cx);
    inbox::init(cx);
    #[cfg(any(debug_assertions, feature = "driver"))]
    gallery::init(cx);
}

/// The main window's size, centred, and title.
pub fn window_options(cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            theme::window_size(),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some("rust-mail".into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

struct MainWindow {
    window: AnyWindowHandle,
    inbox: WeakEntity<Inbox>,
}

impl Global for MainWindow {}

/// Brings the Inbox window to the front, opening it if it is closed, and shows `message` there.
pub fn open_inbox(message: Option<MailKey>, cx: &mut App) {
    let open = cx
        .try_global::<MainWindow>()
        .and_then(|main| Some((main.window, main.inbox.upgrade()?)));
    if let Some((window, inbox)) = open {
        let _ = window.update(cx, |_, window, cx| {
            window.activate_window();
            if let Some(key) = message {
                inbox.update(cx, |inbox, cx| inbox.open_message(key, window, cx));
            }
        });
        return;
    }
    let opening = gpui_kit::open_window(window_options(cx), cx, |window, cx| {
        Theme::sync_system_appearance(Some(window), cx);
        cx.new(|cx| Inbox::new(window, cx))
    });
    cx.spawn(async move |cx| {
        let (window, inbox) = opening.await?;
        cx.update(|cx| {
            cx.set_global(MainWindow {
                window,
                inbox: inbox.downgrade(),
            });
            match message {
                Some(key) => window.update(cx, |_, window, cx| {
                    inbox.update(cx, |inbox, cx| inbox.open_message(key, window, cx));
                }),
                None => Ok(()),
            }
        })
    })
    .detach_and_log_err(cx);
}
