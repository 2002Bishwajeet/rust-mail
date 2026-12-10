use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use app::components::{EmptyState, ReaderHeader, ToolbarButton, Trust, undo_toast};
use app::gallery::Gallery;
use gpui_kit::assets::IconName;
use gpui_kit::component::{ActiveTheme as _, Theme, ThemeMode, WindowExt as _, v_flex};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Background, Bounds, Context, FocusHandle, InteractiveElement as _,
    IntoElement, KeyBinding, ParentElement as _, Render, ScaledPixels, TestAppContext, Window, WindowBounds,
    WindowOptions, actions,
};

actions!(bench, [Archive, Delete, Unbound]);

const KEY_CONTEXT: &str = "Bench";

#[derive(Default, Clone)]
struct Counts {
    archived: Rc<Cell<usize>>,
    deleted: Rc<Cell<usize>>,
    checked: Rc<Cell<usize>>,
    loaded: Rc<Cell<usize>>,
}

struct Bench {
    counts: Counts,
    focus_handle: FocusHandle,
}

impl Render for Bench {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let (archived, deleted) = (self.counts.archived.clone(), self.counts.deleted.clone());
        let (checked, loaded) = (self.counts.checked.clone(), self.counts.loaded.clone());
        v_flex()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(move |_: &Archive, _, _| archived.set(archived.get() + 1))
            .on_action(move |_: &Delete, _, _| deleted.set(deleted.get() + 1))
            .child(ToolbarButton::new(
                "archive",
                IconName::Archive,
                "Archive",
                &Archive,
                KEY_CONTEXT,
            ))
            .child(ToolbarButton::new(
                "archive-unbound",
                IconName::Archive,
                "Archive",
                &Unbound,
                KEY_CONTEXT,
            ))
            .child(
                ToolbarButton::new("delete", IconName::Trash, "Delete", &Delete, KEY_CONTEXT).disabled(true),
            )
            .child(
                ReaderHeader::new("Report", "Alice", "18:00")
                    .trust(Trust {
                        remote_content_blocked: true,
                        ..Trust::default()
                    })
                    .on_load_remote_content(move |_, _, _| loaded.set(loaded.get() + 1)),
            )
            .child(EmptyState::new("No messages in Inbox.").action(
                "check-mail",
                "Check for mail",
                move |_, _, _| checked.set(checked.get() + 1),
            ))
            .into_any_element()
    }
}

fn options() -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            Default::default(),
            app::theme::window_size(),
        ))),
        ..Default::default()
    }
}

fn init(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        app::init(cx);
    });
}

async fn open_bench(cx: &mut TestAppContext) -> (AnyWindowHandle, Counts) {
    init(cx);
    cx.update(|cx| cx.bind_keys([KeyBinding::new("e", Archive, Some(KEY_CONTEXT))]));
    let counts = Counts::default();
    let bench_counts = counts.clone();
    let opening = cx.update(|cx| {
        gpui_kit::open_window(options(), cx, move |window, cx| {
            cx.new(|cx| {
                let focus_handle = cx.focus_handle();
                focus_handle.focus(window, cx);
                Bench {
                    counts: bench_counts,
                    focus_handle,
                }
            })
        })
    });
    let (window, _) = opening.await.expect("open the bench window");
    render(cx, window);
    (window, counts)
}

fn render(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .unwrap();
}

fn click(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) {
    cx.update_window(window, |_, window, cx| window.click(id, cx))
        .unwrap();
    cx.run_until_parked();
}

fn notification_count(cx: &mut TestAppContext, window: AnyWindowHandle) -> usize {
    cx.update_window(window, |_, window, cx| window.notifications(cx).len())
        .unwrap()
}

#[gpui_kit::test]
fn the_product_theme_replaces_the_kit_default(cx: &mut TestAppContext) {
    init(cx);
    assert_eq!(cx.update(|cx| cx.theme().theme_name().clone()), "rust-mail Light");
}

#[gpui_kit::test]
fn dark_mode_uses_the_product_dark_theme(cx: &mut TestAppContext) {
    init(cx);
    cx.update(|cx| Theme::change(ThemeMode::Dark, None, cx));
    assert_eq!(cx.update(|cx| cx.theme().theme_name().clone()), "rust-mail Dark");
}

#[gpui_kit::test]
async fn a_toolbar_button_dispatches_its_action(cx: &mut TestAppContext) {
    let (window, counts) = open_bench(cx).await;
    click(cx, window, "archive");
    assert_eq!(counts.archived.get(), 1);
}

#[gpui_kit::test]
async fn a_disabled_toolbar_button_does_nothing(cx: &mut TestAppContext) {
    let (window, counts) = open_bench(cx).await;
    click(cx, window, "delete");
    assert_eq!(counts.deleted.get(), 0);
}

#[gpui_kit::test]
async fn the_empty_state_runs_its_action(cx: &mut TestAppContext) {
    let (window, counts) = open_bench(cx).await;
    click(cx, window, "check-mail");
    assert_eq!(counts.checked.get(), 1);
}

#[gpui_kit::test]
async fn the_blocked_content_bar_loads_remote_content(cx: &mut TestAppContext) {
    let (window, counts) = open_bench(cx).await;
    click(cx, window, "load-remote-content");
    assert_eq!(counts.loaded.get(), 1);
}

#[gpui_kit::test]
async fn undo_runs_the_handler(cx: &mut TestAppContext) {
    let (window, _) = open_bench(cx).await;
    let undone = Rc::new(Cell::new(0));
    let on_undo = undone.clone();
    cx.update_window(window, |_, window, cx| {
        window.push_notification(
            undo_toast("Message archived.", move |_, _| on_undo.set(on_undo.get() + 1)),
            cx,
        );
    })
    .unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    render(cx, window);
    click(cx, window, "undo");
    assert_eq!(undone.get(), 1);
}

#[gpui_kit::test]
async fn the_undo_toast_leaves_after_five_seconds(cx: &mut TestAppContext) {
    let (window, _) = open_bench(cx).await;
    cx.update_window(window, |_, window, cx| {
        window.push_notification(undo_toast("Message archived.", |_, _| {}), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(4500));
    cx.run_until_parked();
    assert_eq!(notification_count(cx, window), 1);
    cx.executor().advance_clock(Duration::from_millis(1500));
    cx.run_until_parked();
    assert_eq!(notification_count(cx, window), 0);
}

async fn open_gallery(cx: &mut TestAppContext) -> AnyWindowHandle {
    init(cx);
    let opening = cx.update(|cx| {
        gpui_kit::open_window(options(), cx, |window, cx| cx.new(|cx| Gallery::new(window, cx)))
    });
    let (window, _) = opening.await.expect("open the gallery window");
    render(cx, window);
    window
}

#[gpui_kit::test]
async fn the_gallery_shows_the_toolbar_buttons(cx: &mut TestAppContext) {
    let window = open_gallery(cx).await;
    let found = cx
        .update_window(window, |_, window, _| window.try_find("archive").is_some())
        .unwrap();
    assert!(found);
}

fn popover_quads(cx: &mut TestAppContext, window: AnyWindowHandle) -> Vec<Bounds<ScaledPixels>> {
    cx.update_window(window, |_, window, cx| {
        let popover = Background::from(cx.theme().popover);
        window
            .painted_quads()
            .into_iter()
            .filter(|quad| quad.background == popover)
            .map(|quad| quad.bounds)
            .collect()
    })
    .unwrap()
}

/// The width of the tooltip painted while the pointer rests on the element `id`: the one
/// popover-coloured box that hovering adds, which GPUI Kit paints in several layered quads.
fn tooltip_width(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) -> ScaledPixels {
    render(cx, window);
    let before = popover_quads(cx, window);
    cx.update_window(window, |_, window, cx| window.hover(id, cx))
        .unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    render(cx, window);
    let mut added: Vec<_> = popover_quads(cx, window)
        .into_iter()
        .filter(|bounds| !before.contains(bounds))
        .collect();
    added.dedup();
    assert_eq!(added.len(), 1, "one tooltip while hovering {id}");
    added[0].size.width
}

#[gpui_kit::test]
async fn a_toolbar_tooltip_shows_the_key_bound_in_its_context(cx: &mut TestAppContext) {
    let (window, _) = open_bench(cx).await;
    let unbound = tooltip_width(cx, window, "archive-unbound");
    let bound = tooltip_width(cx, window, "archive");
    assert!(
        bound > unbound,
        "a tooltip with a key ({bound:?}) is wider than one without ({unbound:?})"
    );
}
