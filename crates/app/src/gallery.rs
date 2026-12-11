//! Every shared component in every state, for review in light and dark (#18). Debug and driver
//! builds open it with `--gallery`; the driver with `open gallery`, and `hover archive` shows a
//! toolbar button's tooltip. The undo toast stays open at the bottom left, below the first
//! two columns' content, so it covers nothing down to 900x700.

use gpui_kit::assets::IconName;
use gpui_kit::component::sidebar::{Sidebar, SidebarMenu};
use gpui_kit::component::{ActiveTheme as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, FocusHandle, InteractiveElement as _, IntoElement, KeyBinding,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    Window, actions, div,
};

use crate::components::{
    BodyNotice, Density, EmptyState, MailboxRow, MessageRow, ReaderHeader, Signature, ToolbarButton, Trust,
    undo_toast,
};
use crate::reader::Body;
use crate::theme::{self, StyledText as _, TextRole};

actions!(gallery, [Archive, Delete, Reply]);

/// The key context the gallery binds its toolbar keys in.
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
            .h(theme::gallery_mailboxes_height())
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

    fn body_notices(&self, cx: &App) -> impl IntoElement {
        let bodies = [
            Body::Fetching,
            Body::Offline,
            Body::Failed("network error: connection reset".into()),
            Body::Preparing,
        ];
        v_flex()
            .gap(cx.theme().spacing_tokens().md)
            .children(bodies.into_iter().enumerate().map(|(index, body)| {
                let notice =
                    BodyNotice::new(("gallery-body-notice", index), body.notice().unwrap_or_default());
                match body {
                    Body::Failed(_) => notice.on_retry(|_, _, _| {}),
                    _ => notice,
                }
            }))
    }

    fn toolbar(&self, cx: &App) -> impl IntoElement {
        let space = cx.theme().spacing_tokens();
        h_flex()
            .gap(space.xs)
            .child(ToolbarButton::new(
                "archive",
                IconName::Archive,
                "Archive",
                &Archive,
                KEY_CONTEXT,
            ))
            .child(ToolbarButton::new("reply", IconName::Reply, "Reply", &Reply, KEY_CONTEXT).icon_only())
            .child(
                ToolbarButton::new("delete", IconName::Trash, "Delete", &Delete, KEY_CONTEXT).disabled(true),
            )
    }

    fn empty_states(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        let frame = || div().border_1().border_color(theme.border).rounded(theme.radius);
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
        let column = || v_flex().flex_1().gap(space.xl).min_w_0();
        h_flex()
            .id("gallery")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .size_full()
            .items_start()
            .overflow_y_scroll()
            .p(space.xl)
            .gap(space.xl)
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                column()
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
                    .child(section("Empty states", self.empty_states(cx), cx))
                    .child(section("Toolbar", self.toolbar(cx), cx)),
            )
            .child(
                column()
                    .child(section("Reader header", self.reader_headers(cx), cx))
                    .child(section("Reader body, not shown yet", self.body_notices(cx), cx)),
            )
    }
}
