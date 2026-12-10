//! The account setup screen: the address and app password, the IMAP server with its port and
//! security, and the username. The login is checked against the server before the account is
//! saved, with its password in the keyring (SPEC §3.1).

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::form::{field, v_form};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, TestSupportExt as _, Window, div, prelude::FluentBuilder as _,
};

use crate::mail::{Mail, NewAccount};
use crate::theme::{self, StyledText as _, TextRole};

const IMAPS_PORT: &str = "993";

/// What the user typed, before it is checked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountForm {
    pub email: String,
    pub password: String,
    pub host: String,
    pub port: String,
    pub starttls: bool,
    /// Empty for the email address.
    pub username: String,
}

impl AccountForm {
    pub fn validate(&self) -> Result<NewAccount, String> {
        let email = self.email.trim();
        let host = self.host.trim();
        let username = self.username.trim();
        if !email.contains('@') {
            return Err("Enter your email address, like ada@example.org.".into());
        }
        if self.password.is_empty() {
            return Err("Enter the app password.".into());
        }
        if host.is_empty() {
            return Err("Enter the IMAP server, like imap.example.org.".into());
        }
        let port = match self.port.trim().parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => return Err("The port is a number, usually 993.".into()),
        };
        if self.starttls {
            return Err("STARTTLS isn't supported yet. Use the server's TLS port, usually 993.".into());
        }
        Ok(NewAccount {
            email: email.to_owned(),
            password: self.password.clone(),
            host: host.to_owned(),
            port,
            username: if username.is_empty() { email } else { username }.to_owned(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupEvent {
    Added,
    Cancelled,
}

pub struct AccountSetup {
    mail: Entity<Mail>,
    email: Entity<InputState>,
    password: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    username: Entity<InputState>,
    starttls: bool,
    cancellable: bool,
    error: Option<SharedString>,
    checking: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SetupEvent> for AccountSetup {}

impl Focusable for AccountSetup {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.email.read(cx).focus_handle(cx)
    }
}

impl AccountSetup {
    /// `cancellable` offers a way back, for when there is already an account to go back to.
    pub fn new(mail: Entity<Mail>, cancellable: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = |placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let email = input("ada@example.org", window, cx);
        let password = cx.new(|cx| InputState::new(window, cx).masked(true));
        let host = input("imap.example.org", window, cx);
        let port = cx.new(|cx| InputState::new(window, cx).default_value(IMAPS_PORT));
        let username = input("Same as the email address", window, cx);
        let subscriptions = [&email, &password, &host, &port, &username]
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.submit(window, cx);
                    }
                })
            })
            .collect();
        email.update(cx, |email, cx| email.focus(window, cx));
        Self {
            mail,
            email,
            password,
            host,
            port,
            username,
            starttls: false,
            cancellable,
            error: None,
            checking: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn form(&self, cx: &App) -> AccountForm {
        let value = |input: &Entity<InputState>| input.read(cx).value().to_string();
        AccountForm {
            email: value(&self.email),
            password: value(&self.password),
            host: value(&self.host),
            port: value(&self.port),
            starttls: self.starttls,
            username: value(&self.username),
        }
    }

    /// The sentence under the form when the account can't be added.
    pub fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    /// Whether the screen offers a way back; the first account can't be skipped.
    pub fn cancellable(&self) -> bool {
        self.cancellable
    }

    pub fn checking(&self) -> bool {
        self.checking.is_some()
    }

    fn submit(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.checking.is_some() {
            return;
        }
        let account = match self.form(cx).validate() {
            Ok(account) => account,
            Err(error) => {
                self.error = Some(error.into());
                cx.notify();
                return;
            }
        };
        self.error = None;
        let adding = self.mail.update(cx, |mail, cx| mail.add_account(account, cx));
        self.checking = Some(cx.spawn(async move |this, cx| {
            let added = adding.await;
            this.update(cx, |this, cx| {
                this.checking = None;
                match added {
                    Ok(()) => cx.emit(SetupEvent::Added),
                    Err(error) => this.error = Some(error.into()),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }
}

impl Render for AccountSetup {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        let checking = self.checking.is_some();
        v_flex()
            .id("account-setup")
            .size_full()
            .items_center()
            .justify_center()
            .overflow_y_scroll()
            .p(space.xl)
            .child(
                v_flex()
                    .w(theme::setup_form_width())
                    .max_w_full()
                    .gap(space.lg)
                    .child(
                        v_flex()
                            .gap(space.xs)
                            .child(div().text_role(TextRole::Title).child("Add a mail account"))
                            .child(
                                div()
                                    .text_role(TextRole::Chrome)
                                    .text_color(theme.muted_foreground)
                                    .child("Use an app password from your mail provider. It is kept in the system keyring."),
                            ),
                    )
                    .child(
                        v_form()
                            .child(field().label("Email address").child(named("setup-email", Input::new(&self.email))))
                            .child(
                                field()
                                    .label("App password")
                                    .child(named("setup-password", Input::new(&self.password).mask_toggle())),
                            )
                            .child(field().label("IMAP server").child(named("setup-host", Input::new(&self.host))))
                            .child(field().label("Port").child(named("setup-port", Input::new(&self.port))))
                            .child(
                                field().label("Security").child(
                                    RadioGroup::horizontal("security")
                                        .child(Radio::new("tls").label("TLS"))
                                        .child(Radio::new("starttls").label("STARTTLS"))
                                        .selected_index(Some(usize::from(self.starttls)))
                                        .on_click(cx.listener(|this, index: &usize, _, cx| {
                                            this.starttls = *index == 1;
                                            cx.notify();
                                        })),
                                ),
                            )
                            .child(field().label("Username").child(named("setup-username", Input::new(&self.username)))),
                    )
                    .when_some(self.error.clone(), |form, error| {
                        form.child(
                            div()
                                .id("setup-error")
                                .test_support()
                                .text_role(TextRole::Chrome)
                                .text_color(theme.danger)
                                .child(error),
                        )
                    })
                    .child(
                        h_flex()
                            .justify_end()
                            .gap(space.sm)
                            .when(self.cancellable, |buttons| {
                                buttons.child(
                                    Button::new("cancel-setup")
                                        .ghost()
                                        .label("Cancel")
                                        .disabled(checking)
                                        .on_click(cx.listener(|_, _, _, cx| cx.emit(SetupEvent::Cancelled))),
                                )
                            })
                            .child(
                                Button::new("add-account")
                                    .primary()
                                    .label(if checking { "Connecting…" } else { "Add account" })
                                    .disabled(checking)
                                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                            ),
                    ),
            )
    }
}

/// An input whose element id scripted runs click to focus it.
fn named(id: &'static str, input: Input) -> impl IntoElement {
    div().id(id).test_support().child(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alice() -> AccountForm {
        AccountForm {
            email: " alice@example.org ".into(),
            password: "app password".into(),
            host: "imap.example.org".into(),
            port: "993".into(),
            starttls: false,
            username: String::new(),
        }
    }

    #[test]
    fn the_username_defaults_to_the_email_address() {
        assert_eq!(
            alice().validate(),
            Ok(NewAccount {
                email: "alice@example.org".into(),
                password: "app password".into(),
                host: "imap.example.org".into(),
                port: 993,
                username: "alice@example.org".into(),
            })
        );
    }

    #[test]
    fn a_port_must_be_a_number() {
        let form = AccountForm {
            port: "imaps".into(),
            ..alice()
        };
        assert_eq!(form.validate(), Err("The port is a number, usually 993.".into()));
    }

    #[test]
    fn an_address_needs_an_at_sign() {
        let form = AccountForm {
            email: "alice".into(),
            ..alice()
        };
        assert!(
            form.validate()
                .unwrap_err()
                .starts_with("Enter your email address")
        );
    }

    #[test]
    fn a_password_is_required() {
        let form = AccountForm {
            password: String::new(),
            ..alice()
        };
        assert_eq!(form.validate(), Err("Enter the app password.".into()));
    }

    #[test]
    fn starttls_is_refused_with_what_to_do_instead() {
        let form = AccountForm {
            starttls: true,
            port: "143".into(),
            ..alice()
        };
        assert_eq!(
            form.validate(),
            Err("STARTTLS isn't supported yet. Use the server's TLS port, usually 993.".into())
        );
    }
}
