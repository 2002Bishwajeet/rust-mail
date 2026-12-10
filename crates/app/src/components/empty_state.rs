use std::rc::Rc;

use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, v_flex};
use gpui_kit::{
    App, ClickEvent, ElementId, IntoElement, ParentElement as _, RenderOnce, SharedString, Styled as _,
    Window, prelude::FluentBuilder as _,
};

use crate::theme::{StyledText as _, TextRole};

type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// One short sentence and at most one action, centred in the space it fills
/// (docs/DESIGN.md, "Empty states").
#[derive(IntoElement)]
pub struct EmptyState {
    message: SharedString,
    action: Option<(ElementId, SharedString, ClickHandler)>,
}

impl EmptyState {
    pub fn new(message: impl Into<SharedString>) -> Self {
        Self {
            message: message.into(),
            action: None,
        }
    }

    pub fn action(
        mut self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.action = Some((id.into(), label.into(), Rc::new(handler)));
        self
    }
}

impl RenderOnce for EmptyState {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap(space.md)
            .p(space.xxl)
            .text_role(TextRole::Chrome)
            .text_color(theme.muted_foreground)
            .child(self.message)
            .when_some(self.action, |state, (id, label, handler)| {
                state.child(
                    Button::new(id)
                        .small()
                        .label(label)
                        .on_click(move |event, window, cx| handler(event, window, cx)),
                )
            })
    }
}
