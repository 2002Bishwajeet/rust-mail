use std::rc::Rc;

use gpui_kit::component::button::Button;
use gpui_kit::component::notification::Notification;
use gpui_kit::{Anchor, App, SharedString, Window};

struct UndoToast;

/// The toast after an undoable action such as Archive: `message` and an Undo button for five
/// seconds (docs/DESIGN.md, "Motion"), at the bottom left so it never covers the reader header.
/// Undo runs `on_undo` and closes the toast; a newer undo toast replaces an older one.
/// Show it with `window.push_notification(undo_toast(…), cx)`.
pub fn undo_toast(
    message: impl Into<SharedString>,
    on_undo: impl Fn(&mut Window, &mut App) + 'static,
) -> Notification {
    let on_undo = Rc::new(on_undo);
    Notification::new()
        .id::<UndoToast>()
        .placement(Anchor::BottomLeft)
        .message(message)
        .action(move |_, _, cx| {
            let on_undo = on_undo.clone();
            Button::new("undo")
                .label("Undo")
                .on_click(cx.listener(move |toast, _, window, cx| {
                    toast.dismiss(window, cx);
                    on_undo(window, cx);
                }))
        })
        .autohide(true)
}
