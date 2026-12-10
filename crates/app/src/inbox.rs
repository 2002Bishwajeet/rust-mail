use gpui_kit::assets::IconName;
use gpui_kit::base::actions::{SelectDown, SelectUp};
use gpui_kit::component::list::{List, ListDelegate, ListEvent, ListItem, ListState};
use gpui_kit::component::sidebar::{Sidebar, SidebarMenu};
use gpui_kit::component::{ActiveTheme as _, IndexPath, StyledExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, KeyBinding,
    ParentElement as _, Render, Styled as _, Subscription, Window, div, prelude::FluentBuilder as _,
};

use crate::components::{EmptyState, MailboxRow, MessageRow, ReaderHeader};
use crate::messages::{Message, fake_messages};
use crate::theme::{self, StyledText as _, TextRole};

const MESSAGE_COUNT: usize = 10_000;
const KEY_CONTEXT: &str = "MessageList";

/// Binds the message list's keys.
pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("j", SelectDown, Some(KEY_CONTEXT)),
        KeyBinding::new("k", SelectUp, Some(KEY_CONTEXT)),
    ]);
}

/// The main window: mailboxes, the message list and the selected message's header.
pub struct Inbox {
    list: Entity<ListState<MessageList>>,
    unread: usize,
    _subscriptions: Vec<Subscription>,
}

impl Inbox {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let messages = fake_messages(MESSAGE_COUNT);
        let unread = messages.iter().filter(|message| message.unread).count();
        let list = cx.new(|cx| {
            let mut list = ListState::new(MessageList { messages }, window, cx);
            list.set_selected_index(Some(IndexPath::new(0)), window, cx);
            list.focus(window, cx);
            list
        });
        let subscriptions = vec![
            cx.subscribe(&list, |_, _, _: &ListEvent, cx| cx.notify()),
            theme::follow_system_appearance(window, cx),
        ];
        Self {
            list,
            unread,
            _subscriptions: subscriptions,
        }
    }

    /// Row of the selected message, if any.
    pub fn selected_row(&self, cx: &App) -> Option<usize> {
        self.list.read(cx).selected_index().map(|index| index.row)
    }

    fn render_sidebar(&self) -> impl IntoElement {
        Sidebar::new("mailboxes")
            .header(div().font_semibold().child("ada@example.org"))
            .child(
                SidebarMenu::new()
                    .child(
                        MailboxRow::new("Inbox", IconName::Inbox)
                            .unread(self.unread)
                            .active(true),
                    )
                    .child(MailboxRow::new("Starred", IconName::Star))
                    .child(MailboxRow::new("Sent", IconName::Send))
                    .child(MailboxRow::new("Drafts", IconName::FilePen))
                    .child(MailboxRow::new("Archive", IconName::Archive))
                    .child(MailboxRow::new("Trash", IconName::Trash)),
            )
    }

    fn render_reader(&self, cx: &App) -> impl IntoElement {
        let selected = self
            .selected_row(cx)
            .map(|row| &self.list.read(cx).delegate().messages[row]);
        v_flex()
            .flex_1()
            .min_w_0()
            .p(cx.theme().spacing_tokens().xl)
            .map(|reader| match selected {
                Some(message) => reader.child(ReaderHeader::new(
                    message.subject.clone(),
                    message.sender,
                    message.date_label(),
                )),
                None => reader.child(EmptyState::new("No message selected.")),
            })
    }
}

impl Render for Inbox {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        h_flex()
            .items_stretch()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_sidebar())
            .child(
                v_flex()
                    .key_context(KEY_CONTEXT)
                    .w(theme::message_list_width())
                    .flex_shrink_0()
                    .border_r_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .px(space.md)
                            .py(space.md)
                            .gap(space.sm)
                            .child(div().text_role(TextRole::Title).font_semibold().child("Inbox"))
                            .child(
                                div()
                                    .text_role(TextRole::Chrome)
                                    .text_color(theme.muted_foreground)
                                    .child(format!("{} unread", self.unread)),
                            ),
                    )
                    .child(List::new(&self.list).flex_1().min_h_0()),
            )
            .child(self.render_reader(cx))
    }
}

struct MessageList {
    messages: Vec<Message>,
}

impl ListDelegate for MessageList {
    type Item = ListItem;

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.messages.len()
    }

    fn render_item(
        &mut self,
        index: IndexPath,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<ListItem> {
        let message = self.messages.get(index.row)?;
        Some(
            MessageRow::new(message.sender, message.subject.clone(), message.date_label())
                .snippet(message.snippet)
                .unread(message.unread)
                .list_item(("message", message.uid), cx),
        )
    }

    fn set_selected_index(&mut self, _: Option<IndexPath>, _: &mut Window, _: &mut Context<ListState<Self>>) {
    }
}
