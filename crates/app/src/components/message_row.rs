use gpui_kit::assets::IconName;
use gpui_kit::component::list::ListItem;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, ElementId, FontWeight, IntoElement, ParentElement as _, RenderOnce, SharedString, Styled as _,
    Window, div, prelude::FluentBuilder as _,
};

use crate::theme::{self, StyledText as _, TextRole};

/// How much of each message the list shows (docs/DESIGN.md, "Quiet density").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Density {
    /// Two lines, about 56 px: sender and date, then subject and a muted snippet.
    #[default]
    Comfortable,
    /// One line, about 36 px.
    Compact,
}

/// A message in a list. Unread is shown by weight and a dot in the accent colour, flagged by a
/// flag beside the date.
#[derive(IntoElement)]
pub struct MessageRow {
    sender: SharedString,
    subject: SharedString,
    snippet: SharedString,
    date: SharedString,
    unread: bool,
    flagged: bool,
    density: Density,
}

impl MessageRow {
    pub fn new(
        sender: impl Into<SharedString>,
        subject: impl Into<SharedString>,
        date: impl Into<SharedString>,
    ) -> Self {
        Self {
            sender: sender.into(),
            subject: subject.into(),
            snippet: SharedString::default(),
            date: date.into(),
            unread: false,
            flagged: false,
            density: Density::default(),
        }
    }

    pub fn snippet(mut self, snippet: impl Into<SharedString>) -> Self {
        self.snippet = snippet.into();
        self
    }

    pub fn unread(mut self, unread: bool) -> Self {
        self.unread = unread;
        self
    }

    pub fn flagged(mut self, flagged: bool) -> Self {
        self.flagged = flagged;
        self
    }

    pub fn density(mut self, density: Density) -> Self {
        self.density = density;
        self
    }

    /// What assistive technology reads for the row: "Unread, Flagged, Ada Lovelace, Invoice 7,
    /// 18:00".
    pub fn accessibility_label(&self) -> SharedString {
        let unread = if self.unread { "Unread, " } else { "" };
        let flagged = if self.flagged { "Flagged, " } else { "" };
        format!(
            "{unread}{flagged}{}, {}, {}",
            self.sender, self.subject, self.date
        )
        .into()
    }

    /// The row inside a list item under `id`, which draws hover and selection.
    pub fn list_item(self, id: impl Into<ElementId>, cx: &App) -> ListItem {
        let space = cx.theme().spacing_tokens();
        ListItem::new(id)
            .accessibility_label(self.accessibility_label())
            .py(space.sm)
            .px(space.md)
            .child(self)
    }
}

impl RenderOnce for MessageRow {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        let weight = if self.unread {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        };
        let sender = || {
            div()
                .min_w_0()
                .truncate()
                .font_weight(weight)
                .child(self.sender.clone())
        };
        let date = h_flex()
            .flex_shrink_0()
            .gap(space.xs)
            .text_role(TextRole::Meta)
            .text_color(theme.muted_foreground)
            .when(self.flagged, |date| {
                date.child(Icon::new(IconName::Flag).xsmall().text_color(theme.primary))
            })
            .child(self.date.clone());
        let summary = h_flex()
            .flex_wrap()
            .h(TextRole::List.line_height())
            .overflow_hidden()
            .gap(space.sm)
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(weight)
                    .child(self.subject.clone()),
            )
            .when(!self.snippet.is_empty(), |summary| {
                summary.child(
                    div()
                        .flex_1()
                        .min_w(theme::snippet_min_width())
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(self.snippet.clone()),
                )
            });
        let unread_lane = h_flex()
            .w(theme::unread_dot_size())
            .h(TextRole::List.line_height())
            .flex_shrink_0()
            .when(self.unread, |lane| {
                lane.child(
                    div()
                        .size(theme::unread_dot_size())
                        .rounded(theme.radius_full())
                        .bg(theme.primary),
                )
            });

        h_flex()
            .items_start()
            .gap(space.sm)
            .text_role(TextRole::List)
            .child(unread_lane)
            .child(match self.density {
                Density::Comfortable => v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(h_flex().gap(space.sm).child(sender().flex_1()).child(date))
                    .child(summary),
                Density::Compact => h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(space.md)
                    .child(sender().w(theme::sender_column_width()).flex_shrink_0())
                    .child(summary.flex_1().min_w_0())
                    .child(date),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unread_rows_say_so_first() {
        let row = MessageRow::new("Ada Lovelace", "Invoice 7", "18:00").unread(true);
        assert_eq!(
            row.accessibility_label(),
            "Unread, Ada Lovelace, Invoice 7, 18:00"
        );
    }

    #[test]
    fn flagged_rows_say_so() {
        let row = MessageRow::new("Ada Lovelace", "Invoice 7", "18:00").flagged(true);
        assert_eq!(
            row.accessibility_label(),
            "Flagged, Ada Lovelace, Invoice 7, 18:00"
        );
    }

    #[test]
    fn read_rows_leave_the_state_out() {
        let row = MessageRow::new("Ada Lovelace", "Invoice 7", "Dec 8").snippet("Your invoice is ready");
        assert_eq!(row.accessibility_label(), "Ada Lovelace, Invoice 7, Dec 8");
    }

    #[test]
    fn rows_start_comfortable() {
        assert_eq!(MessageRow::new("a", "b", "c").density, Density::Comfortable);
    }
}
