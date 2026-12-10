//! Every shared component in every state, for review in light and dark (#18). Debug and driver
//! builds open it with `--gallery`; the driver with `open gallery`. The undo toast stays open
//! at the bottom left.

use gpui_kit::assets::IconName;
use gpui_kit::component::sidebar::{Sidebar, SidebarMenu};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement,
    KeyBinding, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, actions, div,
};

use crate::components::{
    Density, EmptyState, MailboxRow, MessageRow, ReaderHeader, Signature, ToolbarButton, Trust, undo_toast,
};
use crate::theme::{self, StyledText as _, TextRole};

actions!(gallery, [Archive, Delete, Reply]);

const KEY_CONTEXT: &str = "Gallery";

/// Binds the keys the gallery's toolbar buttons show in their tooltips.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("e", Archive, Some(KEY_CONTEXT)),
        KeyBinding::new("#", Delete, Some(KEY_CONTEXT)),
        KeyBinding::new("r", Reply, Some(KEY_CONTEXT)),
    ]);
}

/// The component gallery window.
pub struct Gallery {
    focus_handle: FocusHandle,
    tooltip: Entity<Tooltip>,
    _appearance: Subscription,
}

impl Gallery {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        cx.defer_in(window, |_, window, cx| {
            window.push_notification(undo_toast("Message archived.", |_, _| {}).autohide(false), cx);
        });
        Self {
            focus_handle,
            tooltip: cx.new(|_| Tooltip::new("Archive").action(&Archive, Some(KEY_CONTEXT))),
            _appearance: theme::follow_system_appearance(window, cx),
        }
    }

    fn message_rows(&self, density: Density, cx: &App) -> impl IntoElement {
        let rows = [
            (
                "Ada Lovelace",
                "Invoice 10000 for your account",
                "Your invoice for December is ready",
                "18:00",
                true,
                false,
            ),
            (
                "Grace Hopper",
                "Re: notes from the planning call",
                "Thanks, the second option reads better",
                "17:23",
                false,
                false,
            ),
            (
                "Mailing list: rust-users",
                "[rust-users] Thread 9: async traits in stable Rust, a long subject that has to truncate",
                "The RFC landed last week",
                "Dec 8",
                true,
                true,
            ),
        ];
        let theme = cx.theme();
        v_flex()
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .bg(theme.colors.list)
            .children(rows.into_iter().enumerate().map(
                |(index, (sender, subject, snippet, date, unread, selected))| {
                    MessageRow::new(sender, subject, date)
                        .snippet(snippet)
                        .unread(unread)
                        .density(density)
                        .list_item((SharedString::from(format!("{density:?}")), index), cx)
                        .selected(selected)
                },
            ))
    }

    fn mailboxes(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .h_40()
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .overflow_hidden()
            .child(
                Sidebar::new("gallery-mailboxes").w_full().child(
                    SidebarMenu::new()
                        .child(
                            MailboxRow::new("Inbox", IconName::Inbox)
                                .unread(3334)
                                .active(true),
                        )
                        .child(MailboxRow::new("Drafts", IconName::FilePen).unread(2))
                        .child(MailboxRow::new("Sent", IconName::Send))
                        .child(MailboxRow::new("Archive", IconName::Archive)),
                ),
            )
    }

    fn reader_headers(&self, cx: &App) -> impl IntoElement {
        let states = [
            Trust {
                encrypted: true,
                signature: Signature::Verified("Alice".into()),
                remote_content_blocked: false,
            },
            Trust {
                encrypted: false,
                signature: Signature::Verified("Alice".into()),
                remote_content_blocked: false,
            },
            Trust {
                encrypted: false,
                signature: Signature::UnknownKey("bob@example.org".into()),
                remote_content_blocked: false,
            },
            Trust {
                encrypted: true,
                signature: Signature::Bad,
                remote_content_blocked: false,
            },
            Trust {
                remote_content_blocked: true,
                ..Trust::default()
            },
        ];
        v_flex()
            .gap(cx.theme().spacing_tokens().xl)
            .children(states.into_iter().map(|trust| {
                ReaderHeader::new("Quarterly report", "Alice Example", "Dec 9, 18:00")
                    .trust(trust)
                    .on_load_remote_content(|_, _, _| {})
            }))
    }

    fn toolbar(&self, cx: &App) -> impl IntoElement {
        let space = cx.theme().spacing_tokens();
        v_flex()
            .gap(space.sm)
            .items_start()
            .child(
                h_flex()
                    .gap(space.xs)
                    .child(ToolbarButton::new(
                        "archive",
                        IconName::Archive,
                        "Archive",
                        &Archive,
                    ))
                    .child(ToolbarButton::new("reply", IconName::Reply, "Reply", &Reply).icon_only())
                    .child(ToolbarButton::new("delete", IconName::Trash, "Delete", &Delete).disabled(true)),
            )
            .child(self.tooltip.clone())
    }

    fn empty_states(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        let frame = || {
            div()
                .h_32()
                .border_1()
                .border_color(theme.border)
                .rounded(theme.radius)
        };
        v_flex()
            .gap(space.sm)
            .child(frame().child(EmptyState::new("No messages in Inbox.").action(
                "check-mail",
                "Check for mail",
                |_, _, _| {},
            )))
            .child(frame().child(EmptyState::new("No message selected.")))
    }
}

fn section(title: &'static str, content: impl IntoElement, cx: &App) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .gap(theme.spacing_tokens().sm)
        .child(
            div()
                .text_role(TextRole::Chrome)
                .font_medium()
                .text_color(theme.muted_foreground)
                .child(title),
        )
        .child(content)
        .into_any_element()
}

impl Render for Gallery {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        let column = || v_flex().gap(space.xl).min_w_0();
        h_flex()
            .id("gallery")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .size_full()
            .flex_wrap()
            .items_start()
            .overflow_y_scroll()
            .p(space.xl)
            .gap(space.xl)
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                column()
                    .w_96()
                    .child(section(
                        "Message rows, comfortable",
                        self.message_rows(Density::Comfortable, cx),
                        cx,
                    ))
                    .child(section(
                        "Message rows, compact",
                        self.message_rows(Density::Compact, cx),
                        cx,
                    ))
                    .child(section("Mailboxes", self.mailboxes(cx), cx)),
            )
            .child(
                column()
                    .w_96()
                    .child(section("Reader header", self.reader_headers(cx), cx)),
            )
            .child(
                column()
                    .w_80()
                    .child(section("Toolbar", self.toolbar(cx), cx))
                    .child(section("Empty states", self.empty_states(cx), cx)),
            )
    }
}
