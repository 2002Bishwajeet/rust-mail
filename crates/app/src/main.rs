use app::components::EmptyState;
use app::{Inbox, Mail};
use gpui_kit::component::Theme;
use gpui_kit::{
    AppContext as _, Bounds, Context, IntoElement, Render, SharedString, TaskExt as _, TitlebarOptions,
    Window, WindowBounds, WindowOptions,
};

/// Shown instead of the inbox when the profile can't be opened.
struct StartupError(SharedString);

impl Render for StartupError {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        EmptyState::new(self.0.clone())
    }
}

fn main() {
    #[cfg(feature = "driver")]
    if std::env::var_os(app::driver::MODE_VARIABLE).is_some() {
        std::process::exit(app::driver::run());
    }
    #[cfg(any(debug_assertions, feature = "driver"))]
    let gallery = std::env::args().any(|argument| argument == "--gallery");
    #[cfg(feature = "driver")]
    let (profile, _scratch) = match app::driver::profile() {
        Ok((profile, scratch)) => (Ok(profile), scratch),
        Err(error) => (Err(error), None),
    };
    #[cfg(not(feature = "driver"))]
    let profile = app::Profile::user();

    gpui_kit::application()
        .with_assets(app::AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            app::init(cx);
            cx.on_window_closed(|cx, _| cx.quit()).detach();
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    app::theme::window_size(),
                    cx,
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some("rust-mail".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            #[cfg(any(debug_assertions, feature = "driver"))]
            if gallery {
                gpui_kit::open_window(options, cx, |window, cx| {
                    Theme::sync_system_appearance(Some(window), cx);
                    cx.new(|cx| app::gallery::Gallery::new(window, cx))
                })
                .detach_and_log_err(cx);
                return;
            }
            let mail = profile.and_then(|profile| Mail::open(profile, cx));
            match mail {
                Ok(mail) => gpui_kit::open_window(options, cx, move |window, cx| {
                    Theme::sync_system_appearance(Some(window), cx);
                    cx.new(|cx| Inbox::new(mail, window, cx))
                })
                .detach_and_log_err(cx),
                Err(error) => gpui_kit::open_window(options, cx, move |window, cx| {
                    Theme::sync_system_appearance(Some(window), cx);
                    cx.new(|_| StartupError(format!("rust-mail can't open its mail: {error}").into()))
                })
                .detach_and_log_err(cx),
            }
        });
}
