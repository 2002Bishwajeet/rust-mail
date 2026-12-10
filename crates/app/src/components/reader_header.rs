use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::{
    App, ClickEvent, IntoElement, ParentElement as _, RenderOnce, SharedString, Styled as _, Window, div,
    prelude::FluentBuilder as _,
};

use crate::theme::{StyledText as _, TextRole};

/// The state of a message's OpenPGP signature.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Signature {
    #[default]
    None,
    /// Signed by this person, with a key the user trusts.
    Verified(SharedString),
    /// Signed by this person, with a key that is not verified.
    UnknownKey(SharedString),
    /// The signature does not match the message.
    Bad,
}

/// What the reader shows about a message's protection (docs/DESIGN.md, "Trust is visible").
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trust {
    pub encrypted: bool,
    pub signature: Signature,
    pub remote_content_blocked: bool,
}

impl Trust {
    /// The plain-language trust line: "Encrypted · Signed by Alice".
    pub fn summary(&self) -> SharedString {
        let encryption = if self.encrypted {
            "Encrypted"
        } else {
            "Not encrypted"
        };
        let signature = match &self.signature {
            Signature::None => "Not signed".to_string(),
            Signature::Verified(signer) => format!("Signed by {signer}"),
            Signature::UnknownKey(signer) => format!("Signed by {signer}, key not verified"),
            Signature::Bad => "Signature doesn't match the message".to_string(),
        };
        format!("{encryption} · {signature}").into()
    }

    fn icon(&self) -> IconName {
        match (&self.signature, self.encrypted) {
            (Signature::Bad, _) => IconName::ShieldAlert,
            (_, true) => IconName::Lock,
            (Signature::Verified(_), false) => IconName::ShieldCheck,
            (Signature::UnknownKey(_), false) => IconName::ShieldQuestionMark,
            (Signature::None, false) => IconName::LockOpen,
        }
    }
}

type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// The top of the reader: subject, sender and date, the trust line, and the blocked-content bar.
#[derive(IntoElement)]
pub struct ReaderHeader {
    subject: SharedString,
    sender: SharedString,
    date: SharedString,
    trust: Trust,
    on_load_remote_content: Option<ClickHandler>,
}

impl ReaderHeader {
    pub fn new(
        subject: impl Into<SharedString>,
        sender: impl Into<SharedString>,
        date: impl Into<SharedString>,
    ) -> Self {
        Self {
            subject: subject.into(),
            sender: sender.into(),
            date: date.into(),
            trust: Trust::default(),
            on_load_remote_content: None,
        }
    }

    pub fn trust(mut self, trust: Trust) -> Self {
        self.trust = trust;
        self
    }

    /// Shows a Load button on the blocked-content bar.
    pub fn on_load_remote_content(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_load_remote_content = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for ReaderHeader {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        let trust_color = if self.trust.signature == Signature::Bad {
            theme.danger
        } else {
            theme.muted_foreground
        };

        v_flex()
            .gap(space.md)
            .child(
                v_flex()
                    .gap(space.xs)
                    .child(
                        div()
                            .text_role(TextRole::Title)
                            .font_semibold()
                            .child(self.subject),
                    )
                    .child(
                        h_flex()
                            .gap(space.sm)
                            .text_role(TextRole::Chrome)
                            .child(div().min_w_0().truncate().child(self.sender))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(theme.muted_foreground)
                                    .child(self.date),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_start()
                            .gap(space.xs)
                            .text_role(TextRole::Chrome)
                            .text_color(trust_color)
                            .child(
                                h_flex()
                                    .h(TextRole::Chrome.line_height())
                                    .flex_shrink_0()
                                    .child(Icon::new(self.trust.icon()).small()),
                            )
                            .child(div().flex_1().min_w_0().child(self.trust.summary())),
                    ),
            )
            .when(self.trust.remote_content_blocked, |header| {
                header.child(
                    h_flex()
                        .gap(space.sm)
                        .px(space.md)
                        .py(space.xs)
                        .rounded(theme.radius)
                        .bg(theme.muted)
                        .text_role(TextRole::Chrome)
                        .text_color(theme.muted_foreground)
                        .child(Icon::new(IconName::ImageOff).small())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child("Remote content blocked to protect your privacy."),
                        )
                        .when_some(self.on_load_remote_content, |bar, handler| {
                            bar.child(
                                Button::new("load-remote-content")
                                    .ghost()
                                    .xsmall()
                                    .label("Load")
                                    .on_click(move |event, window, cx| handler(event, window, cx)),
                            )
                        }),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(encrypted: bool, signature: Signature) -> SharedString {
        Trust {
            encrypted,
            signature,
            remote_content_blocked: false,
        }
        .summary()
    }

    #[test]
    fn encrypted_and_verified() {
        assert_eq!(
            summary(true, Signature::Verified("Alice".into())),
            "Encrypted · Signed by Alice"
        );
    }

    #[test]
    fn plain_mail_says_it_is_unprotected() {
        assert_eq!(summary(false, Signature::None), "Not encrypted · Not signed");
    }

    #[test]
    fn an_unknown_key_is_named_as_unverified() {
        assert_eq!(
            summary(false, Signature::UnknownKey("bob@example.org".into())),
            "Not encrypted · Signed by bob@example.org, key not verified"
        );
    }

    #[test]
    fn a_bad_signature_is_explained() {
        assert_eq!(
            summary(true, Signature::Bad),
            "Encrypted · Signature doesn't match the message"
        );
    }

    #[test]
    fn a_bad_signature_outranks_encryption_in_the_glyph() {
        let trust = Trust {
            encrypted: true,
            signature: Signature::Bad,
            remote_content_blocked: false,
        };
        assert_eq!(trust.icon(), IconName::ShieldAlert);
    }

    #[test]
    fn encrypted_mail_shows_a_lock() {
        let trust = Trust {
            encrypted: true,
            ..Trust::default()
        };
        assert_eq!(trust.icon(), IconName::Lock);
    }
}
