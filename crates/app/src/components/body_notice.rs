use std::rc::Rc;

use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, v_flex};
use gpui_kit::{
    App, ClickEvent, ElementId, InteractiveElement as _, IntoElement, ParentElement as _, RenderOnce,
    SharedString, Styled as _, TestSupportExt as _, Window, div, prelude::FluentBuilder as _,
};

use crate::theme::{StyledText as _, TextRole};

type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// The sentence the reader shows in place of a body it can't show yet, with a Retry button when
/// the download failed.
#[derive(IntoElement)]
pub struct BodyNotice {
    id: ElementId,
    text: SharedString,
    retry: Option<ClickHandler>,
}

impl BodyNotice {
    pub fn new(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            text: text.into(),
            retry: None,
        }
    }

    pub fn on_retry(mut self, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.retry = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for BodyNotice {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        v_flex()
            .items_start()
            .gap(theme.spacing_tokens().md)
            .child(
                div()
                    .id(self.id)
                    .text_role(TextRole::Chrome)
                    .text_color(theme.muted_foreground)
                    .child(self.text)
                    .test_support(),
            )
            .when_some(self.retry, |notice, handler| {
                notice.child(
                    Button::new("retry-download")
                        .small()
                        .label("Retry")
                        .on_click(move |event, window, cx| handler(event, window, cx)),
                )
            })
    }
}
