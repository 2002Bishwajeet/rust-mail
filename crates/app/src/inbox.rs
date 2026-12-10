use gpui_kit::assets::IconName;
use gpui_kit::base::actions::{SelectDown, SelectUp};
use gpui_kit::component::list::{List, ListDelegate, ListEvent, ListItem, ListState};
use gpui_kit::component::sidebar::{Sidebar, SidebarMenu, SidebarMenuItem};
use gpui_kit::component::{ActiveTheme as _, Icon, IndexPath, StyledExt as _, Theme, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement, KeyBinding,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _,
};

use crate::messages::{Message, fake_messages, newsletters};
use crate::reader::{Reader, ToggleRemoteContent, ToggleSimplified};

const MESSAGE_COUNT: usize = 10_000;
const LIST_KEY_CONTEXT: &str = "MessageList";
/// The whole window, where the reader's keys work.
pub(crate) const KEY_CONTEXT: &str = "Inbox";

/// Binds the message list's and the reader's keys. Call once after `gpui_kit::init`.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("j", SelectDown, Some(LIST_KEY_CONTEXT)),
        KeyBinding::new("k", SelectUp, Some(LIST_KEY_CONTEXT)),
        KeyBinding::new("i", ToggleRemoteContent, Some(KEY_CONTEXT)),
        KeyBinding::new("v", ToggleSimplified, Some(KEY_CONTEXT)),
    ]);
}

/// The main window: mailboxes, the message list and the selected message.
pub struct Inbox {
    list: Entity<ListState<MessageList>>,
    reader: Entity<Reader>,
    unread: usize,
    _subscriptions: Vec<Subscription>,
}

impl Inbox {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut messages = newsletters(MESSAGE_COUNT as u64 + 1);
        messages.extend(fake_messages(MESSAGE_COUNT));
        let unread = messages.iter().filter(|message| message.unread).count();
        let reader = cx.new(|cx| {
            let mut reader = Reader::new();
            reader.show(messages.first().cloned(), cx);
            reader
        });
        let list = cx.new(|cx| {
            let mut list = ListState::new(MessageList { messages }, window, cx);
            list.set_selected_index(Some(IndexPath::new(0)), window, cx);
            list.focus(window, cx);
            list
        });
        let subscriptions = vec![
            cx.subscribe(&list, |this, list, _: &ListEvent, cx| {
                let list = list.read(cx);
                let selected = list
                    .selected_index()
                    .and_then(|index| list.delegate().messages.get(index.row))
                    .cloned();
                this.reader.update(cx, |reader, cx| reader.show(selected, cx));
                cx.notify();
            }),
            cx.observe_window_appearance(window, |_, window, cx| {
                Theme::sync_system_appearance(Some(window), cx);
            }),
        ];
        Self {
            list,
            reader,
            unread,
            _subscriptions: subscriptions,
        }
    }

    /// Row of the selected message, if any.
    pub fn selected_row(&self, cx: &App) -> Option<usize> {
        self.list.read(cx).selected_index().map(|index| index.row)
    }

    pub fn reader(&self) -> &Entity<Reader> {
        &self.reader
    }

    fn render_sidebar(&self) -> impl IntoElement {
        let unread: SharedString = self.unread.to_string().into();
        Sidebar::new("mailboxes")
            .header(div().font_semibold().child("ada@example.org"))
            .child(
                SidebarMenu::new()
                    .child(
                        SidebarMenuItem::new("Inbox")
                            .icon(Icon::new(IconName::Inbox))
                            .active(true)
                            .suffix(move |_, cx| {
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(unread.clone())
                            }),
                    )
                    .child(SidebarMenuItem::new("Starred").icon(Icon::new(IconName::Star)))
                    .child(SidebarMenuItem::new("Sent").icon(Icon::new(IconName::Send)))
                    .child(SidebarMenuItem::new("Drafts").icon(Icon::new(IconName::FilePen)))
                    .child(SidebarMenuItem::new("Archive").icon(Icon::new(IconName::Archive)))
                    .child(SidebarMenuItem::new("Trash").icon(Icon::new(IconName::Trash))),
            )
    }
}

impl Render for Inbox {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .key_context(KEY_CONTEXT)
            .on_action(cx.listener(|this, _: &ToggleRemoteContent, _, cx| {
                this.reader
                    .update(cx, |reader, cx| reader.toggle_remote_content(cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleSimplified, _, cx| {
                this.reader.update(cx, |reader, cx| reader.toggle_simplified(cx));
            }))
            .items_stretch()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_sidebar())
            .child(
                v_flex()
                    .key_context(LIST_KEY_CONTEXT)
                    .w_96()
                    .flex_shrink_0()
                    .border_r_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .px_4()
                            .py_3()
                            .gap_2()
                            .child(div().text_lg().font_semibold().child("Inbox"))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("{} unread", self.unread)),
                            ),
                    )
                    .child(List::new(&self.list).flex_1().min_h_0()),
            )
            .child(self.reader.clone())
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
        let date = message.date_label();
        let label = format!(
            "{}{}, {}, {}",
            if message.unread { "Unread, " } else { "" },
            message.sender,
            message.subject,
            date
        );
        let (weight, subject_color) = if message.unread {
            (FontWeight::SEMIBOLD, cx.theme().foreground)
        } else {
            (FontWeight::NORMAL, cx.theme().muted_foreground)
        };
        Some(
            ListItem::new(("message", message.uid))
                .accessibility_label(label)
                .py_2()
                .child(
                    h_flex()
                        .items_start()
                        .gap_2()
                        .text_sm()
                        .child(
                            h_flex()
                                .h_5()
                                .w_2()
                                .flex_shrink_0()
                                .when(message.unread, |gutter| {
                                    gutter.child(div().size_2().rounded_full().bg(cx.theme().primary))
                                }),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .font_weight(weight)
                                                .child(message.sender.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(date),
                                        ),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .font_weight(weight)
                                        .text_color(subject_color)
                                        .child(message.subject.clone()),
                                ),
                        ),
                ),
        )
    }

    fn set_selected_index(&mut self, _: Option<IndexPath>, _: &mut Window, _: &mut Context<ListState<Self>>) {
    }
}
