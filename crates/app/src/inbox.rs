use gpui_kit::assets::IconName;
use gpui_kit::base::actions::{Confirm, SelectDown, SelectUp};
use gpui_kit::component::input::{Escape, Input, InputEvent, InputState};
use gpui_kit::component::list::{List, ListDelegate, ListEvent, ListItem, ListState};
use gpui_kit::component::sidebar::{Sidebar, SidebarMenu};
use gpui_kit::component::{ActiveTheme as _, Icon, IndexPath, StyledExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement, KeyBinding,
    ParentElement as _, Render, Styled as _, Subscription, Window, actions, div, prelude::FluentBuilder as _,
};

use engine::{MailKey, Query};

use crate::components::{EmptyState, MailboxRow, MessageRow};
use crate::messages::{FAKE_INBOX, Message, fake_messages, newsletters, search};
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

actions!(inbox, [FocusSearch, FocusMessageList]);

/// Binds the message list's and the reader's keys.
pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("j", SelectDown, Some(LIST_KEY_CONTEXT)),
        KeyBinding::new("k", SelectUp, Some(LIST_KEY_CONTEXT)),
        KeyBinding::new("i", ToggleRemoteContent, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("shift-i", RetryRemoteContent, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("v", ToggleSimplified, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("/", FocusSearch, Some(TYPING_FREE_CONTEXT)),
        KeyBinding::new("escape", FocusMessageList, Some(WINDOW_KEY_CONTEXT)),
        KeyBinding::new("up", LineUp, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("down", LineDown, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("pageup", PageUp, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("shift-space", PageUp, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("pagedown", PageDown, Some(reader::KEY_CONTEXT)),
        KeyBinding::new("space", PageDown, Some(reader::KEY_CONTEXT)),
    ]);
}

/// What the message list shows.
#[derive(Clone, Copy, PartialEq)]
enum Listing {
    Everything,
    /// The search box's matches; `any_word` when no message had every word.
    Found {
        count: usize,
        any_word: bool,
    },
}

/// The main window: mailboxes, the message list and the selected message.
pub struct Inbox {
    list: Entity<ListState<MessageList>>,
    reader: Entity<Reader>,
    search: Entity<InputState>,
    listing: Listing,
    shown: Option<u64>,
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
        let shown = messages.first().map(|message| message.uid);
        let reader = cx.new(|cx| {
            let mut reader = Reader::new(cx);
            reader.show(messages.first().cloned(), cx);
            reader
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search mail"));
        let list = cx.new(|cx| {
            let mut list = ListState::new(
                MessageList {
                    all: messages,
                    found: None,
                },
                window,
                cx,
            );
            list.set_selected_index(Some(IndexPath::new(0)), window, cx);
            list.focus(window, cx);
            list
        });
        let subscriptions = vec![
            cx.subscribe(&list, |this, list, _: &ListEvent, cx| {
                let list = list.read(cx);
                let selected = list
                    .selected_index()
                    .and_then(|index| list.delegate().messages().get(index.row))
                    .cloned();
                this.show(selected, cx);
            }),
            cx.subscribe_in(
                &search,
                window,
                |this, search, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let text = search.read(cx).value();
                        this.filter(&text, window, cx);
                    }
                    InputEvent::PressEnter { .. } => this.open_first_result(window, cx),
                    InputEvent::Focus | InputEvent::Blur => {}
                },
            ),
            theme::follow_system_appearance(window, cx),
        ];
        Self {
            list,
            reader,
            search,
            listing: Listing::Everything,
            shown,
            unread,
            _subscriptions: subscriptions,
        }
    }

    /// Selects and shows the message at `key`, as a click on its notification asks.
    pub fn open_message(&mut self, key: MailKey, window: &mut Window, cx: &mut Context<Self>) {
        if self.listing != Listing::Everything {
            self.clear_search(window, cx);
        }
        let found = self.list.update(cx, |list, cx| {
            let row = list
                .delegate()
                .messages()
                .iter()
                .position(|message| message.key() == Some(key))?;
            list.set_selected_index(Some(IndexPath::new(row)), window, cx);
            list.scroll_to_selected_item(window, cx);
            list.focus(window, cx);
            list.delegate().messages().get(row).cloned()
        });
        if found.is_some() {
            self.show(found, cx);
        }
    }

    /// Lists the messages `text` finds, or every message when it is blank, keeping the shown
    /// message selected when it is among them.
    fn filter(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let query = Query::parse(text);
        let shown = self.shown;
        self.listing = self.list.update(cx, |list, cx| {
            let messages = list.delegate_mut();
            let listing = if query.is_empty() {
                messages.found = None;
                Listing::Everything
            } else {
                let (found, any_word) = search(&messages.all, &query);
                let listing = Listing::Found {
                    count: found.len(),
                    any_word,
                };
                messages.found = Some(found);
                listing
            };
            let row = messages
                .messages()
                .iter()
                .position(|message| Some(message.uid) == shown);
            list.set_selected_index(row.map(IndexPath::new), window, cx);
            if row.is_some() {
                list.scroll_to_selected_item(window, cx);
            }
            listing
        });
        cx.notify();
    }

    fn open_first_result(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let first = self.list.update(cx, |list, cx| {
            list.focus(window, cx);
            let first = list.delegate().messages().first().cloned();
            if first.is_some() {
                list.set_selected_index(Some(IndexPath::new(0)), window, cx);
                list.scroll_to_selected_item(window, cx);
            }
            first
        });
        if first.is_some() {
            self.show(first, cx);
        }
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search
            .update(cx, |search, cx| search.set_value("", window, cx));
        self.filter("", window, cx);
        self.list.update(cx, |list, cx| list.focus(window, cx));
    }

    fn show(&mut self, message: Option<Message>, cx: &mut Context<Self>) {
        self.shown = message.as_ref().map(|message| message.uid);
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
        let inbox = cx.entity().downgrade();
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        let count = match self.listing {
            Listing::Everything => format!("{} unread", self.unread),
            Listing::Found { count, .. } => format!("{count} found"),
        };
        let messages = match self.listing {
            Listing::Found { count: 0, .. } => EmptyState::new("No messages match.")
                .action("clear-search", "Clear search", move |_, window, cx| {
                    inbox.update(cx, |inbox, cx| inbox.clear_search(window, cx)).ok();
                })
                .into_any_element(),
            _ => List::new(&self.list).flex_1().min_h_0().into_any_element(),
        };
        h_flex()
            .key_context(WINDOW_KEY_CONTEXT)
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.search.update(cx, |search, cx| search.focus(window, cx));
            }))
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
                                    .child(count),
                            ),
                    )
                    .child(
                        div()
                            .px(space.md)
                            .pb(space.sm)
                            .on_action(cx.listener(|this, _: &Escape, window, cx| {
                                this.clear_search(window, cx);
                            }))
                            .child(
                                Input::new(&self.search)
                                    .prefix(Icon::new(IconName::Search))
                                    .aria_label("Search mail"),
                            ),
                    )
                    .when(
                        matches!(self.listing, Listing::Found { any_word: true, .. }),
                        |column| {
                            column.child(
                                div()
                                    .px(space.md)
                                    .pb(space.sm)
                                    .text_role(TextRole::Chrome)
                                    .text_color(theme.muted_foreground)
                                    .child("No message has all of these words. Showing messages with any of them."),
                            )
                        },
                    )
                    .child(messages),
            )
            .child(self.reader.clone())
    }
}

struct MessageList {
    all: Vec<Message>,
    found: Option<Vec<Message>>,
}

impl MessageList {
    fn messages(&self) -> &[Message] {
        self.found.as_deref().unwrap_or(&self.all)
    }
}

impl ListDelegate for MessageList {
    type Item = ListItem;

    fn items_count(&self, _: usize, _: &App) -> usize {
        self.messages().len()
    }

    fn render_item(
        &mut self,
        index: IndexPath,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<ListItem> {
        let message = self.messages().get(index.row)?;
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
