//! A recipient field: the addresses finished as chips, the one being typed after them, and the
//! known addresses starting with it to pick from (SPEC §3.6). An address becomes a chip at a comma
//! or semicolon, on Enter and when the field loses focus; a click on a chip takes it back for
//! editing, and Backspace in the empty field takes back the last one.
// Adapted from Aviary's `src/ui/addresses.rs` (`RecipientInput`, Apache-2.0), see
// THIRD_PARTY_NOTICES.md.

use engine::{Address, is_valid_email, parse_addresses, split_typed};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Backspace, Enter, Escape, Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, ElementId, Entity, EventEmitter, Focusable as _, InteractiveElement as _,
    IntoElement, KeyBinding, MouseButton, ParentElement as _, Render, SharedString, Styled as _,
    Subscription, TestSupportExt as _, Window, actions, div, prelude::FluentBuilder as _,
};

use crate::mail::Mail;
use crate::theme::{self, StyledText as _, TextRole};

actions!(
    recipients,
    [
        /// Stops suggesting the highlighted address.
        ForgetSuggestion
    ]
);

const KEY_CONTEXT: &str = "RecipientInput";
const FORGET_KEY: &str = "shift-delete";

pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new(
        FORGET_KEY,
        ForgetSuggestion,
        Some("RecipientInput > Input"),
    )]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecipientEvent {
    Changed,
    Focused,
}

pub struct RecipientInput {
    id: SharedString,
    mail: Entity<Mail>,
    recipients: Vec<Address>,
    input: Entity<InputState>,
    suggestions: Vec<Address>,
    selected: usize,
    _subscription: Subscription,
}

impl EventEmitter<RecipientEvent> for RecipientInput {}

impl RecipientInput {
    /// `id` names the field's elements for the driver: `{id}`, `{id}-chip-0`, `{id}-suggestion-0`.
    pub fn new(
        id: &str,
        recipients: Vec<Address>,
        mail: Entity<Mail>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx));
        let subscription =
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        this.commit_finished(window, cx);
                        this.refresh_suggestions(cx);
                        cx.emit(RecipientEvent::Changed);
                    }
                    InputEvent::PressEnter { secondary: false, .. } => this.commit_typed(window, cx),
                    InputEvent::PressEnter { .. } => {}
                    InputEvent::Blur => {
                        this.commit_typed(window, cx);
                        this.suggestions.clear();
                        cx.notify();
                    }
                    InputEvent::Focus => cx.emit(RecipientEvent::Focused),
                },
            );
        Self {
            id: id.to_owned().into(),
            mail,
            recipients,
            input,
            suggestions: Vec::new(),
            selected: 0,
            _subscription: subscription,
        }
    }

    /// The chips' addresses, then those typed after them.
    pub fn addresses(&self, cx: &App) -> Vec<Address> {
        let mut addresses = self.recipients.clone();
        addresses.extend(parse_addresses(&self.input.read(cx).value()));
        addresses
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn commit_finished(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (finished, rest) = split_typed(&self.input.read(cx).value());
        if finished.is_empty() {
            return;
        }
        self.recipients.extend(finished);
        self.input
            .update(cx, |input, cx| input.set_value(rest, window, cx));
        cx.notify();
    }

    fn commit_typed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = parse_addresses(&self.input.read(cx).value());
        if typed.is_empty() {
            return;
        }
        self.recipients.extend(typed);
        self.suggestions.clear();
        self.input.update(cx, |input, cx| input.set_value("", window, cx));
        cx.emit(RecipientEvent::Changed);
        cx.notify();
    }

    fn edit(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.recipients.len() {
            return;
        }
        let recipient = self.recipients.remove(index);
        self.input.update(cx, |input, cx| {
            input.set_value(mail_mime::display_address(&recipient), window, cx);
            input.focus(window, cx);
        });
        cx.emit(RecipientEvent::Changed);
        cx.notify();
    }

    fn remove(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.recipients.len() {
            self.recipients.remove(index);
            cx.emit(RecipientEvent::Changed);
            cx.notify();
        }
    }

    fn edit_last_on_empty_backspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.input.read(cx).value().is_empty() && !self.recipients.is_empty() {
            cx.stop_propagation();
            self.edit(self.recipients.len() - 1, window, cx);
        }
    }

    fn refresh_suggestions(&mut self, cx: &mut Context<Self>) {
        let typed = self.input.read(cx).value();
        let typed = typed.trim();
        self.suggestions = if typed.is_empty() {
            Vec::new()
        } else {
            let chosen = &self.recipients;
            let mut suggestions = self.mail.read(cx).suggest(typed);
            suggestions.retain(|address| {
                !chosen
                    .iter()
                    .any(|chip| chip.email.eq_ignore_ascii_case(&address.email))
            });
            suggestions
        };
        self.selected = self.selected.min(self.suggestions.len().saturating_sub(1));
        cx.notify();
    }

    fn move_selection(&mut self, down: bool, cx: &mut Context<Self>) {
        let count = self.suggestions.len();
        if count == 0 {
            return;
        }
        cx.stop_propagation();
        self.selected = if down {
            (self.selected + 1) % count
        } else {
            (self.selected + count - 1) % count
        };
        cx.notify();
    }

    fn accept(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(address) = self.suggestions.get(index).cloned() else {
            return;
        };
        self.recipients.push(address);
        self.suggestions.clear();
        self.input.update(cx, |input, cx| input.set_value("", window, cx));
        cx.emit(RecipientEvent::Changed);
        cx.notify();
    }

    fn forget_selected(&mut self, cx: &mut Context<Self>) {
        let Some(address) = self.suggestions.get(self.selected).cloned() else {
            return;
        };
        cx.stop_propagation();
        if let Err(error) = self
            .mail
            .update(cx, |mail, _| mail.forget_contact(&address.email))
        {
            log::warn!("{} is still suggested: {error}", address.email);
        }
        self.refresh_suggestions(cx);
    }

    fn render_chip(
        &self,
        index: usize,
        address: &Address,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        let label = address.name.clone().unwrap_or_else(|| address.email.clone());
        h_flex()
            .flex_none()
            .gap(space.xs)
            .rounded_full()
            .border_1()
            .border_color(if is_valid_email(&address.email) {
                theme.border
            } else {
                theme.danger
            })
            .bg(theme.secondary)
            .child(
                Button::new(ElementId::Name(format!("{}-chip-{index}", self.id).into()))
                    .ghost()
                    .xsmall()
                    .label(label)
                    .tooltip(address.email.clone())
                    .on_click(cx.listener(move |this, _, window, cx| this.edit(index, window, cx))),
            )
            .child(
                Button::new(ElementId::Name(format!("{}-remove-{index}", self.id).into()))
                    .ghost()
                    .xsmall()
                    .icon(Icon::new(IconName::Close))
                    .accessibility_label(format!("Remove {}", address.email))
                    .on_click(cx.listener(move |this, _, _, cx| this.remove(index, cx))),
            )
    }

    fn render_suggestions(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        let rows = self.suggestions.iter().enumerate().map(|(index, address)| {
            let selected = index == self.selected;
            h_flex()
                .id(ElementId::Name(format!("{}-suggestion-{index}", self.id).into()))
                .test_support()
                .gap(space.sm)
                .px(space.sm)
                .py(space.xs)
                .rounded(theme.radius)
                .cursor_pointer()
                .when(selected, |row| row.bg(theme.list_active))
                .when(!selected, |row| row.hover(|style| style.bg(theme.list_hover)))
                .child(
                    div()
                        .text_role(TextRole::List)
                        .child(address.name.clone().unwrap_or_else(|| address.email.clone())),
                )
                .when(address.name.is_some(), |row| {
                    row.child(
                        div()
                            .text_role(TextRole::Meta)
                            .text_color(theme.muted_foreground)
                            .child(address.email.clone()),
                    )
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.accept(index, window, cx);
                    }),
                )
        });
        v_flex()
            .p(space.xs)
            .gap(space.xs)
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .children(rows)
            .child(
                div()
                    .px(space.sm)
                    .text_role(TextRole::Meta)
                    .text_color(theme.muted_foreground)
                    .child("Shift+Delete stops suggesting the highlighted address."),
            )
    }
}

impl Render for RecipientInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.input.focus_handle(cx).is_focused(window);
        let chips: Vec<_> = self
            .recipients
            .clone()
            .iter()
            .enumerate()
            .map(|(index, address)| self.render_chip(index, address, cx).into_any_element())
            .collect();
        let suggestions = (focused && !self.suggestions.is_empty()).then(|| self.render_suggestions(cx));
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        v_flex()
            .id(self.id.clone())
            .test_support()
            .w_full()
            .min_w_0()
            .gap(space.xs)
            .key_context(KEY_CONTEXT)
            .capture_action(cx.listener(|this, _: &Backspace, window, cx| {
                this.edit_last_on_empty_backspace(window, cx);
            }))
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| this.move_selection(false, cx)))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| this.move_selection(true, cx)))
            .capture_action(cx.listener(|this, action: &Enter, window, cx| {
                if !action.secondary && !this.suggestions.is_empty() {
                    cx.stop_propagation();
                    this.accept(this.selected, window, cx);
                }
            }))
            .capture_action(cx.listener(|this, _: &Escape, _, cx| {
                if !this.suggestions.is_empty() {
                    cx.stop_propagation();
                    this.suggestions.clear();
                    cx.notify();
                }
            }))
            .capture_action(cx.listener(|this, _: &ForgetSuggestion, _, cx| this.forget_selected(cx)))
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap(space.xs)
                    .px(space.xs)
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(if focused { theme.ring } else { theme.input })
                    .children(chips)
                    .child(
                        Input::new(&self.input)
                            .appearance(false)
                            .flex_1()
                            .min_w(theme::recipient_input_width()),
                    ),
            )
            .children(suggestions)
    }
}
