use app::Inbox;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, TestAppContext, WindowBounds, WindowOptions, px, size,
};

async fn open_inbox(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<Inbox>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        app::init(cx);
    });
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            Default::default(),
            size(px(1280.), px(800.)),
        ))),
        ..Default::default()
    };
    let opening =
        cx.update(|cx| gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Inbox::new(window, cx))));
    let (window, inbox) = opening.await.expect("open the inbox window");
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    (window, inbox)
}

fn press(cx: &mut TestAppContext, window: AnyWindowHandle, key: &str) {
    cx.update_window(window, |_, window, cx| window.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}

fn selected_row(cx: &mut TestAppContext, inbox: &Entity<Inbox>) -> Option<usize> {
    cx.update(|cx| inbox.read(cx).selected_row(cx))
}

#[gpui_kit::test]
async fn the_newest_message_starts_selected(cx: &mut TestAppContext) {
    let (_, inbox) = open_inbox(cx).await;
    assert_eq!(selected_row(cx, &inbox), Some(0));
}

#[gpui_kit::test]
async fn pressing_j_moves_the_selection_down(cx: &mut TestAppContext) {
    let (window, inbox) = open_inbox(cx).await;
    press(cx, window, "j");
    press(cx, window, "j");
    assert_eq!(selected_row(cx, &inbox), Some(2));
}

#[gpui_kit::test]
async fn pressing_k_moves_the_selection_up(cx: &mut TestAppContext) {
    let (window, inbox) = open_inbox(cx).await;
    press(cx, window, "j");
    press(cx, window, "j");
    press(cx, window, "k");
    assert_eq!(selected_row(cx, &inbox), Some(1));
}

#[gpui_kit::test]
async fn arrow_keys_move_the_selection(cx: &mut TestAppContext) {
    let (window, inbox) = open_inbox(cx).await;
    press(cx, window, "down");
    press(cx, window, "down");
    press(cx, window, "up");
    assert_eq!(selected_row(cx, &inbox), Some(1));
}
