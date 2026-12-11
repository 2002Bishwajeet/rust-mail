use gpui_kit::assets::IconName;
use gpui_kit::base::actions::{Confirm, SelectDown, SelectUp};
use gpui_kit::component::list::{List, ListDelegate, ListEvent, ListItem, ListState};
use gpui_kit::component::sidebar::{Sidebar, SidebarMenu};
use gpui_kit::component::{ActiveTheme as _, IndexPath, StyledExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement, KeyBinding,
    ParentElement as _, Render, Styled as _, Subscription, Window, actions, div,
};

use engine::MailKey;

use crate::components::{MailboxRow, MessageRow};
use crate::messages::{FAKE_INBOX, Message, fake_messages, newsletters};
use crate::reader::{
    self, LineDown, LineUp, PageDown, PageUp, Reader, RetryRemoteContent, ToggleRemoteContent,
    ToggleSimplified,
};
use crate::theme::{self, StyledText as _, TextRole};

const MESSAGE_COUNT: usize = 10_000;
const LIST_KEY_CONTEXT: &str = "MessageList";
pub(crate) const WINDOW_KEY_CONTEXT: &str = "Inbox";
/// Single-letter keys must not fire while a text input has focus: gpui-kit's inputs set the
/// "Input" key context.
const TYPING_FREE_CONTEXT: &str = "Inbox && !Input";

actions!(inbox, [FocusMessageList]);

/// Binds the message list's and the reader's keys.
pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("j", SelectDown, Some(LIST_KEY_CONTEXT)),
        KeyBinding::new("k", SelectUp, Some(LIST_KEY_CONTEXT)),
        KeyBinding::new("i", ToggleRemoteContent, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("shift-i", RetryRemoteContent, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("v", ToggleSimplified, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("escape", FocusMessageList, Some(WINDOW_KEY_CONTEXT)),
        KeyBinding::new("up", LineUp, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("down", LineDown, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("pageup", PageUp, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("shift-space", PageUp, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("pagedown", PageDown, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("space", PageDown, Some(reader::KEY_CONTEXT)),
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
        crate::desktop::set_unread(unread, cx);
        crate::desktop::set_viewing(Some(FAKE_INBOX), cx);
        let reader = cx.new(|cx| {
            let mut reader = Reader::new(cx);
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
                this.show(selected, cx);
            }),
            theme::follow_system_appearance(window, cx),
        ];
        Self {
            list,
            reader,
            unread,
            _subscriptions: subscriptions,
        }
    }

    /// Selects and shows the message at `key`, as a click on its notification asks.
    pub fn open_message(&mut self, key: MailKey, window: &mut Window, cx: &mut Context<Self>) {
        let found = self.list.update(cx, |list, cx| {
            let row = list
                .delegate()
                .messages
                .iter()
                .position(|message| message.key() == Some(key))?;
            list.set_selected_index(Some(IndexPath::new(row)), window, cx);
            list.scroll_to_selected_item(window, cx);
            list.focus(window, cx);
            list.delegate().messages.get(row).cloned()
        });
        if found.is_some() {
            self.show(found, cx);
        }
    }

    fn show(&mut self, message: Option<Message>, cx: &mut Context<Self>) {
        if let Some(key) = message.as_ref().and_then(Message::key) {
            crate::desktop::read(key, cx);
        }
        self.reader.update(cx, |reader, cx| reader.show(message, cx));
        cx.notify();
    }

    /// Row of the selected message, if any.
    pub fn selected_row(&self, cx: &App) -> Option<usize> {
        self.list.read(cx).selected_index().map(|index| index.row)
    }

    pub fn reader(&self) -> &Entity<Reader> {
        &self.reader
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
}

impl Render for Inbox {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        h_flex()
            .key_context(WINDOW_KEY_CONTEXT)
            .on_action(cx.listener(|this, _: &ToggleRemoteContent, _, cx| {
                this.reader
                    .update(cx, |reader, cx| reader.toggle_remote_content(cx));
            }))
            .on_action(cx.listener(|this, _: &RetryRemoteContent, _, cx| {
                this.reader
                    .update(cx, |reader, cx| reader.retry_remote_content(cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleSimplified, _, cx| {
                this.reader.update(cx, |reader, cx| reader.toggle_simplified(cx));
            }))
            .on_action(cx.listener(|this, _: &FocusMessageList, window, cx| {
                this.list.update(cx, |list, cx| list.focus(window, cx));
            }))
            .items_stretch()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_sidebar())
            .child(
                v_flex()
                    .key_context(LIST_KEY_CONTEXT)
                    .capture_action(cx.listener(|this, _: &Confirm, window, cx| {
                        if this.selected_row(cx).is_some() {
                            this.reader.focus_handle(cx).focus(window, cx);
                        }
                    }))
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
        Some(
            MessageRow::new(
                message.sender.clone(),
                message.subject.clone(),
                message.date_label(),
            )
            .snippet(message.snippet)
            .unread(message.unread)
            .list_item(("message", message.uid), cx),
        )
    }

    fn set_selected_index(&mut self, _: Option<IndexPath>, _: &mut Window, _: &mut Context<ListState<Self>>) {
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{FocusHandle, TestAppContext, WindowOptions};

    use super::*;

    struct Probe {
        typing: FocusHandle,
        reading: FocusHandle,
        toggles: usize,
    }

    impl Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .key_context(WINDOW_KEY_CONTEXT)
                .on_action(cx.listener(|this, _: &ToggleSimplified, _, _| this.toggles += 1))
                .child(
                    div()
                        .id("field")
                        .key_context("Input")
                        .track_focus(&self.typing)
                        .size_full(),
                )
                .child(div().id("list").track_focus(&self.reading).size_full())
        }
    }

    #[gpui_kit::test]
    async fn single_letter_keys_do_not_fire_while_a_text_input_has_focus(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            init(cx);
        });
        let opening = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|cx| Probe {
                    typing: cx.focus_handle(),
                    reading: cx.focus_handle(),
                    toggles: 0,
                })
            })
        });
        let (window, probe) = opening.await.expect("open the probe window");
        let press_v = |cx: &mut TestAppContext, focus: fn(&Probe) -> FocusHandle| {
            cx.update_window(window, |_, window, cx| {
                window.focus(&focus(probe.read(cx)), cx);
                window.render_frame(cx);
                window.press("v", cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update(|cx| probe.read(cx).toggles)
        };
        let typing = press_v(cx, |probe| probe.typing.clone());
        let reading = press_v(cx, |probe| probe.reading.clone());
        assert_eq!((typing, reading), (0, 1));
    }
}
