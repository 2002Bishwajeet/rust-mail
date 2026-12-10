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
            app::theme::window_size(),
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

fn settle(cx: &mut TestAppContext, window: AnyWindowHandle) {
    for _ in 0..3 {
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    }
}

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

fn focused(cx: &mut TestAppContext, window: AnyWindowHandle, id: (&'static str, u64)) -> Option<bool> {
    cx.update_window(window, |_, window, _| window.find(id).focused())
        .unwrap()
}

#[gpui_kit::test]
async fn enter_moves_the_focus_to_the_reader_and_escape_back_to_the_list(cx: &mut TestAppContext) {
    let (window, inbox) = open_inbox(cx).await;
    settle(cx, window);
    press(cx, window, "enter");
    let reader_focused = focused(cx, window, ("message-body", NEWEST_UID));
    press(cx, window, "j");
    let row_in_reader = selected_row(cx, &inbox);
    press(cx, window, "escape");
    press(cx, window, "j");
    assert_eq!(
        (reader_focused, row_in_reader, selected_row(cx, &inbox)),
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
    let (window, _) = open_inbox(cx).await;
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
async fn tab_and_shift_tab_move_through_the_links_and_enter_opens_one(cx: &mut TestAppContext) {
    let (window, _) = open_inbox(cx).await;
    settle(cx, window);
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
    let (window, inbox) = open_inbox(cx).await;
    settle(cx, window);
    press(cx, window, "enter");
    press(cx, window, "tab");
    let link_focused = focused(cx, window, ("link", 0));
    press(cx, window, "v");
    settle(cx, window);
    let reader_focused = focused(cx, window, ("message-body", NEWEST_UID));
    press(cx, window, "escape");
    press(cx, window, "j");
    assert_eq!(
        (link_focused, reader_focused, selected_row(cx, &inbox)),
        (Some(true), Some(true), Some(1))
    );
}
