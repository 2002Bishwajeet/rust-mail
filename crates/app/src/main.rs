use app::Inbox;
use gpui_kit::component::Theme;
use gpui_kit::{
    AppContext as _, Bounds, TaskExt as _, TitlebarOptions, WindowBounds, WindowOptions, px, size,
};

fn main() {
    #[cfg(feature = "driver")]
    if std::env::var_os(app::driver::MODE_VARIABLE).is_some() {
        std::process::exit(app::driver::run());
    }

    gpui_kit::application().with_assets(app::AppAssets).run(|cx| {
        gpui_kit::init(cx);
        app::init(cx);
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1280.), px(800.)),
                cx,
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some("rust-mail".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            Theme::sync_system_appearance(Some(window), cx);
            cx.new(|cx| Inbox::new(window, cx))
        })
        .detach_and_log_err(cx);
    });
}
