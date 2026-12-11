//! The command palette (Ctrl-K, or Cmd-K on macOS): the main window's actions with their keys,
//! and a way to every mailbox, filtered as you type (docs/DESIGN.md, "Keyboard everything").

use std::rc::Rc;

use engine::MailboxId;
use gpui_kit::component::command::{Command, CommandItem, CommandState};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::{WindowExt as _, h_flex};
use gpui_kit::{
    Action, App, AppContext as _, FocusHandle, ParentElement as _, SharedString, Styled as _, WeakEntity,
    Window,
};

use crate::inbox::{Inbox, WINDOW_KEY_CONTEXT};

pub(crate) enum Run {
    /// Dispatched to the message list, as if its key were pressed there.
    Action(Box<dyn Action>),
    Mailbox(MailboxId),
}

pub(crate) struct Entry {
    pub(crate) label: SharedString,
    pub(crate) run: Run,
}

impl Entry {
    pub(crate) fn action(label: impl Into<SharedString>, action: impl Action) -> Entry {
        Entry {
            label: label.into(),
            run: Run::Action(Box::new(action)),
        }
    }
}

/// Opens the palette over the window. A chosen action goes to `list`, the message list's focus.
pub(crate) fn open(
    entries: Vec<Entry>,
    inbox: WeakEntity<Inbox>,
    list: FocusHandle,
    window: &mut Window,
    cx: &mut App,
) {
    let state = cx.new(|cx| CommandState::new(window, cx));
    let entries = Rc::new(entries);
    let palette = state.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        let items: Vec<_> = entries.iter().map(item).collect();
        let (entries, inbox, list) = (entries.clone(), inbox.clone(), list.clone());
        dialog.close_button(false).child(
            Command::new(&palette)
                .items(items)
                .placeholder("Type a command or a mailbox")
                .on_confirm(move |index, window, cx| {
                    window.close_dialog(cx);
                    match entries.get(index.row).map(|entry| &entry.run) {
                        Some(Run::Action(action)) => {
                            let (action, list) = (action.boxed_clone(), list.clone());
                            window.defer(cx, move |window, cx| {
                                list.dispatch_action(action.as_ref(), window, cx)
                            });
                        }
                        Some(Run::Mailbox(mailbox)) => {
                            let (mailbox, inbox) = (*mailbox, inbox.clone());
                            window.defer(cx, move |window, cx| {
                                inbox
                                    .update(cx, |inbox, cx| inbox.select_mailbox(mailbox, window, cx))
                                    .ok();
                            });
                        }
                        None => {}
                    }
                }),
        )
    });
    state.update(cx, |state, cx| state.focus(window, cx));
}

/// The palette resolves keys from its own focus, which is outside the main window's key context,
/// so each row shows its key itself.
fn item(entry: &Entry) -> CommandItem {
    let label = entry.label.clone();
    let action = match &entry.run {
        Run::Action(action) => Some(action.boxed_clone()),
        Run::Mailbox(_) => None,
    };
    CommandItem::new().label(label.clone()).child(move |window, _| {
        let key = action
            .as_ref()
            .and_then(|action| Kbd::binding_for_action(action.as_ref(), Some(WINDOW_KEY_CONTEXT), window));
        h_flex()
            .w_full()
            .justify_between()
            .child(label.clone())
            .children(key)
    })
}
