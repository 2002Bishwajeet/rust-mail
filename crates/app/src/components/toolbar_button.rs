use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Icon, Sizable as _};
use gpui_kit::{
    Action, App, ElementId, IntoElement, RenderOnce, SharedString, Window, prelude::FluentBuilder as _,
};

/// A quiet toolbar command. Clicking it dispatches `action`, and its tooltip shows the label
/// with the key bound to that action (docs/DESIGN.md, "Keyboard everything").
#[derive(IntoElement)]
pub struct ToolbarButton {
    id: ElementId,
    icon: IconName,
    label: SharedString,
    action: Box<dyn Action>,
    icon_only: bool,
    disabled: bool,
}

impl ToolbarButton {
    pub fn new(
        id: impl Into<ElementId>,
        icon: IconName,
        label: impl Into<SharedString>,
        action: &dyn Action,
    ) -> Self {
        Self {
            id: id.into(),
            icon,
            label: label.into(),
            action: action.boxed_clone(),
            icon_only: false,
            disabled: false,
        }
    }

    /// Draws the icon alone; the label stays the accessible name and the tooltip.
    pub fn icon_only(mut self) -> Self {
        self.icon_only = true;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

impl RenderOnce for ToolbarButton {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let action = self.action;
        Button::new(self.id)
            .ghost()
            .small()
            .icon(Icon::new(self.icon))
            .when(!self.icon_only, |button| button.label(self.label.clone()))
            .accessibility_label(self.label.clone())
            .tooltip_with_action(self.label, action.as_ref(), None)
            .disabled(self.disabled)
            .on_click(move |_, window, cx| window.dispatch_action(action.boxed_clone(), cx))
    }
}
