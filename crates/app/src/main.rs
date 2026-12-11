#[cfg(any(debug_assertions, feature = "driver"))]
use gpui_kit::AppContext as _;
use gpui_kit::TaskExt as _;
#[cfg(any(debug_assertions, feature = "driver"))]
use gpui_kit::component::Theme;

fn main() -> std::process::ExitCode {
    if std::env::args().nth(1).as_deref() == Some("mcp") {
        return mail_mcp::run_default();
    }
    #[cfg(feature = "driver")]
    if std::env::var_os(app::driver::MODE_VARIABLE).is_some() {
        std::process::exit(app::driver::run());
    }
    #[cfg(any(debug_assertions, feature = "driver"))]
    let gallery = std::env::args().any(|argument| argument == "--gallery");
    #[cfg(debug_assertions)]
    let demo_mail = std::env::args().any(|argument| argument == "--demo-mail");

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
            app::desktop::start(cx);
            #[cfg(debug_assertions)]
            if demo_mail {
                app::desktop::demo(std::time::Duration::from_secs(5), cx);
            }
            app::open_inbox(None, cx);
        });
    std::process::ExitCode::SUCCESS
}
