use app::Mail;
use app::components::EmptyState;
use gpui_kit::component::Theme;
use gpui_kit::{AppContext as _, Context, IntoElement, Render, SharedString, TaskExt as _, Window};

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
            cx.on_window_closed(|cx, _| {
                if !app::desktop::keeps_running(cx) {
                    cx.quit();
                }
            })
            .detach();
            #[cfg(any(debug_assertions, feature = "driver"))]
            if gallery {
                gpui_kit::open_window(app::window_options(cx), cx, |window, cx| {
                    Theme::sync_system_appearance(Some(window), cx);
                    cx.new(|cx| app::gallery::Gallery::new(window, cx))
                })
                .detach_and_log_err(cx);
                return;
            }
            match profile.and_then(|profile| Mail::open(profile, cx)) {
                Ok(mail) => {
                    app::desktop::start(cx);
                    app::keep_mail(mail, cx);
                    app::open_inbox(None, cx);
                }
                Err(error) => {
                    gpui_kit::open_window(app::window_options(cx), cx, move |window, cx| {
                        Theme::sync_system_appearance(Some(window), cx);
                        cx.new(|_| StartupError(format!("rust-mail can't open its mail: {error}").into()))
                    })
                    .detach_and_log_err(cx);
                }
            }
        });
}
