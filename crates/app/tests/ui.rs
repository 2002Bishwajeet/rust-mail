use app::{BodyView, Inbox, Reader, Remote};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, ScrollDelta, TestAppContext, WindowBounds,
    WindowOptions, point, px, size,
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

/// Renders frames until the reader's background render has landed.
fn settle(cx: &mut TestAppContext, window: AnyWindowHandle) {
    for _ in 0..3 {
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    }
}

/// The first corpus newsletter, which the inbox opens with.
const NEWEST_UID: u64 = 10_001;

fn reader(cx: &mut TestAppContext, inbox: &Entity<Inbox>) -> Entity<Reader> {
    cx.update(|cx| inbox.read(cx).reader().clone())
}

#[gpui_kit::test]
async fn the_selected_newsletter_is_laid_out_by_blitz(cx: &mut TestAppContext) {
    let (window, inbox) = open_inbox(cx).await;
    settle(cx, window);
    let reader = reader(cx, &inbox);
    assert!(cx.update(|cx| reader.read(cx).shows_page()));
}

/// The width of the newest message's page and of the box it is laid out in, rounded down to a
/// whole logical pixel as the reader rounds it.
fn page_and_body_widths(cx: &mut TestAppContext, window: AnyWindowHandle) -> (f32, f32) {
    cx.update_window(window, |_, window, _| {
        let page = window.find(("page", NEWEST_UID)).bounds().size.width;
        let body = window.find(("message-content", NEWEST_UID)).bounds().size.width;
        (f32::from(page), f32::from(body).floor())
    })
    .unwrap()
}

#[gpui_kit::test]
async fn the_page_is_rendered_at_the_reader_width_and_again_when_it_changes(cx: &mut TestAppContext) {
    let (window, _) = open_inbox(cx).await;
    settle(cx, window);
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
    let (window, _) = open_inbox(cx).await;
    settle(cx, window);
    cx.update_window(window, |_, window, cx| window.click(("link", 0usize), cx))
        .unwrap();
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://click.example-news.com/?u=1&id=abc")
    );
}

#[gpui_kit::test]
async fn the_body_scrolls(cx: &mut TestAppContext) {
    let (window, _) = open_inbox(cx).await;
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
    let (window, inbox) = open_inbox(cx).await;
    settle(cx, window);
    let reader = reader(cx, &inbox);
    press(cx, window, "v");
    let simplified = cx.update(|cx| reader.read(cx).view());
    press(cx, window, "v");
    settle(cx, window);
    let original = cx.update(|cx| (reader.read(cx).view(), reader.read(cx).shows_page()));
    assert_eq!(
        (simplified, original),
        (BodyView::Simplified, (BodyView::Original, true))
    );
}

#[gpui_kit::test]
async fn the_simplified_text_is_shown_as_markdown(cx: &mut TestAppContext) {
    let (window, _) = open_inbox(cx).await;
    press(cx, window, "v");
    settle(cx, window);
    let markdown = cx
        .update_window(window, |_, window, _| {
            window.try_find(("simplified-text", NEWEST_UID))
        })
        .unwrap();
    assert!(markdown.is_some());
}

/// In the simplified view nothing is fetched, so the toggle can be tested without a network.
#[gpui_kit::test]
async fn pressing_i_toggles_remote_content(cx: &mut TestAppContext) {
    let (window, inbox) = open_inbox(cx).await;
    let reader = reader(cx, &inbox);
    let remote = |cx: &mut TestAppContext| cx.update(|cx| reader.read(cx).remote());
    press(cx, window, "v");
    let blocked = remote(cx);
    press(cx, window, "i");
    let allowed = remote(cx);
    press(cx, window, "i");
    assert_eq!(
        (blocked, allowed, remote(cx)),
        (Remote::Blocked, Remote::Allowed, Remote::Blocked)
    );
}

#[gpui_kit::test]
async fn remote_content_is_blocked_again_for_the_next_message(cx: &mut TestAppContext) {
    let (window, inbox) = open_inbox(cx).await;
    let reader = reader(cx, &inbox);
    press(cx, window, "v");
    press(cx, window, "i");
    press(cx, window, "j");
    assert_eq!(cx.update(|cx| reader.read(cx).remote()), Remote::Blocked);
}
