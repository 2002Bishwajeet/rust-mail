//! The compose pane over the reader (docs/DESIGN.md, "Layout"; SPEC §3.6): To, Cc, Bcc and Subject
//! collapsed into one line until focused, the user's text above the quoted original, the
//! attached files, and the checks before sending. The draft is kept in the store every few
//! seconds and saved to the server's Drafts once typing pauses and when the pane closes.

use std::path::PathBuf;
use std::time::Duration;

use engine::{
    AccountId, Answer, AttachedFile, LARGE_ATTACHMENTS, LocalDraft, MessageId, is_valid_email,
    mentions_attachment,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::attachment::{
    Attachment, AttachmentContent, AttachmentDescription, AttachmentGroup, AttachmentMedia, AttachmentTitle,
};
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Enter, Escape, Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    Action, App, AppContext as _, Bounds, Context, DragMoveEvent, Entity, EventEmitter, ExternalPaths,
    FocusHandle, Focusable, InteractiveElement as _, IntoElement, KeyBinding, MouseButton, MouseUpEvent,
    ParentElement as _, PathPromptOptions, Pixels, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, TestSupportExt as _, Window, actions, div, prelude::FluentBuilder as _,
};

use crate::mail::Mail;
use crate::recipients::{RecipientEvent, RecipientInput};
use crate::theme::{self, StyledText as _, TextRole};

actions!(
    compose,
    [
        /// Sends the draft, after asking about a missing subject or a forgotten attachment.
        Send,
        /// Closes the compose pane, keeping the draft.
        Close,
        AttachFiles,
        /// Deletes the draft, after asking.
        Discard,
        /// Opens To, Cc, Bcc and Subject for editing.
        EditRecipients
    ]
);

pub(crate) const KEY_CONTEXT: &str = "Compose";
const SEND_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-enter"
} else {
    "ctrl-enter"
};
const ATTACH_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-shift-a"
} else {
    "ctrl-shift-a"
};
const DISCARD_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-shift-d"
} else {
    "ctrl-shift-d"
};
const EDIT_RECIPIENTS_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-shift-t"
} else {
    "ctrl-shift-t"
};
/// How often the draft is kept in the store while it changes.
const AUTOSAVE: Duration = Duration::from_secs(3);
/// After this many autosaves without a change, typing has paused: the draft goes to the server.
const PAUSE: u32 = 3;
/// The quoted message is sent whole; the pane shows its beginning.
const QUOTE_LINES_SHOWN: usize = 200;

pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(SEND_KEY, Send, Some(KEY_CONTEXT)),
        KeyBinding::new("escape", Close, Some(KEY_CONTEXT)),
        KeyBinding::new(ATTACH_KEY, AttachFiles, Some(KEY_CONTEXT)),
        KeyBinding::new(DISCARD_KEY, Discard, Some(KEY_CONTEXT)),
        KeyBinding::new(EDIT_RECIPIENTS_KEY, EditRecipients, Some(KEY_CONTEXT)),
    ]);
}

/// The compose pane closed: the draft was sent, kept or discarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Closed;

/// What to ask before sending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    NoSubject,
    ForgottenAttachment,
}

/// The questions to ask before sending `draft`, in order, or why it can't be sent.
fn before_sending(draft: &LocalDraft) -> Result<Vec<Check>, String> {
    let recipients = draft.recipients();
    if recipients.is_empty() {
        return Err("Add a recipient to send the message.".into());
    }
    if let Some(wrong) = recipients.iter().find(|address| !is_valid_email(&address.email)) {
        return Err(format!(
            "\u{201c}{}\u{201d} isn't an email address. Correct it to send the message.",
            wrong.email
        ));
    }
    let mut checks = Vec::new();
    if draft.subject.trim().is_empty() {
        checks.push(Check::NoSubject);
    }
    if draft.attachments.is_empty()
        && (mentions_attachment(&draft.subject) || mentions_attachment(&draft.text))
    {
        checks.push(Check::ForgottenAttachment);
    }
    Ok(checks)
}

/// A draft from what the mime crate prepared: a new message, or a reply or forward with its
/// headers and quote.
pub fn local_draft(
    id: u64,
    account: AccountId,
    answers: Option<(MessageId, Answer)>,
    draft: mail_mime::Draft,
) -> LocalDraft {
    LocalDraft {
        id,
        account,
        answers,
        from: draft.from,
        to: draft.to,
        cc: draft.cc,
        bcc: Vec::new(),
        subject: draft.subject,
        text: draft.text,
        quoted: draft.quoted,
        in_reply_to: draft.in_reply_to,
        references: draft.references,
        attachments: Vec::new(),
        sending: false,
    }
}

/// A file size as people read it.
/// The line under `files` attachments of `total` bytes, and whether it warns that they are too
/// large for many servers.
fn attachments_note(files: usize, total: u64) -> (String, bool) {
    let files = match files {
        1 => "1 file".to_owned(),
        count => format!("{count} files"),
    };
    if total > LARGE_ATTACHMENTS {
        let note = format!(
            "{files}, {} in total. Many mail servers refuse messages over {}.",
            format_size(total),
            format_size(LARGE_ATTACHMENTS)
        );
        (note, true)
    } else {
        (format!("{files}, {}", format_size(total)), false)
    }
}

// Adapted from Aviary's `src/ui/attachments.rs` (`format_size`, Apache-2.0), see
// THIRD_PARTY_NOTICES.md.
pub(crate) fn format_size(size: u64) -> String {
    match size {
        1 => "1 byte".to_owned(),
        0..1_000 => format!("{size} bytes"),
        1_000..1_000_000 => format!("{:.0} KB", size as f64 / 1e3),
        _ => format!("{:.1} MB", size as f64 / 1e6),
    }
}

pub struct Compose {
    mail: Entity<Mail>,
    /// The draft apart from what its fields hold.
    draft: LocalDraft,
    to: Entity<RecipientInput>,
    cc: Entity<RecipientInput>,
    bcc: Entity<RecipientInput>,
    subject: Entity<InputState>,
    body: Entity<TextareaState>,
    /// To, Cc, Bcc and Subject are open for editing rather than summed up in one line.
    expanded: bool,
    /// Changed since it was last kept in the store.
    unkept: bool,
    /// Kept in the store since it was last saved to the server: the autosaves since then.
    unsaved_on_server: Option<u32>,
    /// Files being dragged over the pane, and its bounds.
    dragged_in: Option<(Bounds<Pixels>, Vec<PathBuf>)>,
    focus_handle: FocusHandle,
    _autosave: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<Closed> for Compose {}

impl Focusable for Compose {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Compose {
    /// Opens `draft`. A reply starts in its text with the headers summed up; anything else
    /// starts in To.
    pub fn new(mail: Entity<Mail>, draft: LocalDraft, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let recipients =
            |id: &str, addresses: &[engine::Address], window: &mut Window, cx: &mut Context<Self>| {
                let mail = mail.clone();
                let addresses = addresses.to_vec();
                cx.new(|cx| RecipientInput::new(id, addresses, mail, window, cx))
            };
        let to = recipients("compose-to", &draft.to, window, cx);
        let cc = recipients("compose-cc", &draft.cc, window, cx);
        let bcc = recipients("compose-bcc", &draft.bcc, window, cx);
        let subject = cx.new(|cx| {
            let mut subject = InputState::new(window, cx).placeholder("Subject");
            subject.set_value(draft.subject.clone(), window, cx);
            subject
        });
        let body = cx.new(|cx| {
            let mut body = TextareaState::new(window, cx).placeholder("Write your message");
            body.set_value(draft.text.clone(), window, cx);
            body
        });
        let mut subscriptions = Vec::new();
        for field in [&to, &cc, &bcc] {
            subscriptions.push(
                cx.subscribe_in(
                    field,
                    window,
                    |this, _, event: &RecipientEvent, _, cx| match event {
                        RecipientEvent::Changed => this.changed(cx),
                        RecipientEvent::Focused => this.expand(cx),
                    },
                ),
            );
        }
        subscriptions.push(cx.subscribe_in(
            &subject,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => this.changed(cx),
                InputEvent::Focus => this.expand(cx),
                InputEvent::PressEnter { .. } | InputEvent::Blur => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &body,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => this.changed(cx),
                InputEvent::Focus => {
                    this.expanded = false;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } | InputEvent::Blur => {}
            },
        ));
        let autosave = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(AUTOSAVE).await;
                if this.update(cx, |this, cx| this.autosave(cx)).is_err() {
                    break;
                }
            }
        });
        let answering =
            matches!(draft.answers, Some((_, Answer::Reply | Answer::ReplyAll))) && !draft.to.is_empty();
        let compose = Self {
            mail,
            draft,
            to,
            cc,
            bcc,
            subject,
            body,
            expanded: !answering,
            unkept: false,
            unsaved_on_server: None,
            dragged_in: None,
            focus_handle: cx.focus_handle(),
            _autosave: autosave,
            _subscriptions: subscriptions,
        };
        if answering {
            compose.body.update(cx, |body, cx| body.focus(window, cx));
        } else {
            compose.to.update(cx, |to, cx| to.focus(window, cx));
        }
        compose
    }

    /// The draft as its fields stand.
    pub fn draft(&self, cx: &App) -> LocalDraft {
        LocalDraft {
            to: self.to.read(cx).addresses(cx),
            cc: self.cc.read(cx).addresses(cx),
            bcc: self.bcc.read(cx).addresses(cx),
            subject: self.subject.read(cx).value().to_string(),
            text: self.body.read(cx).value().to_string(),
            ..self.draft.clone()
        }
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.unkept = true;
        cx.notify();
    }

    fn expand(&mut self, cx: &mut Context<Self>) {
        if !self.expanded {
            self.expanded = true;
            cx.notify();
        }
    }

    fn edit_recipients(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.expand(cx);
        self.to.update(cx, |to, cx| to.focus(window, cx));
    }

    fn autosave(&mut self, cx: &mut Context<Self>) {
        if self.unkept {
            self.keep(cx);
        } else if let Some(quiet) = self.unsaved_on_server.as_mut() {
            *quiet += 1;
            if *quiet >= PAUSE {
                self.save_to_server(cx);
            }
        }
    }

    fn keep(&mut self, cx: &mut Context<Self>) {
        let draft = self.draft(cx);
        match self.mail.update(cx, |mail, _| mail.keep_draft(&draft)) {
            Ok(()) => {
                self.unkept = false;
                self.unsaved_on_server = Some(0);
            }
            Err(error) => log::warn!("draft {} wasn't kept: {error}", draft.id),
        }
    }

    fn save_to_server(&mut self, cx: &mut Context<Self>) {
        self.unsaved_on_server = None;
        let draft = self.draft(cx);
        self.mail
            .update(cx, |mail, cx| mail.save_draft_to_server(draft, cx));
    }

    /// Keeps the draft, here and on the server, and closes the pane.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.unkept {
            self.keep(cx);
        }
        if self.unsaved_on_server.is_some() {
            self.save_to_server(cx);
        }
        cx.emit(Closed);
    }

    fn send(&mut self, confirmed: &[Check], window: &mut Window, cx: &mut Context<Self>) {
        let draft = self.draft(cx);
        let checks = match before_sending(&draft) {
            Ok(checks) => checks,
            Err(problem) => {
                window.push_notification(problem, cx);
                self.edit_recipients(window, cx);
                return;
            }
        };
        if let Some(check) = checks.into_iter().find(|check| !confirmed.contains(check)) {
            let mut confirmed = confirmed.to_vec();
            confirmed.push(check);
            self.ask(check, confirmed, window, cx);
            return;
        }
        match self.mail.update(cx, |mail, cx| mail.send(draft, cx)) {
            Ok(()) => cx.emit(Closed),
            Err(error) => window.push_notification(format!("The message wasn't sent: {error}"), cx),
        }
    }

    fn ask(&mut self, check: Check, confirmed: Vec<Check>, window: &mut Window, cx: &mut Context<Self>) {
        let (title, description, send) = match check {
            Check::NoSubject => (
                "Send without a subject?",
                "Recipients see \u{201c}(no subject)\u{201d} in their mail list.",
                "Send",
            ),
            Check::ForgottenAttachment => (
                "Send without an attachment?",
                "The message mentions an attachment, but no file is attached.",
                "Send anyway",
            ),
        };
        let this = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let this = this.clone();
            let confirmed = confirmed.clone();
            alert
                .title(title)
                .description(description)
                .ok_text(send)
                .cancel_text("Keep editing")
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    let (this, confirmed) = (this.clone(), confirmed.clone());
                    window.defer(cx, move |window, cx| {
                        this.update(cx, |this, cx| this.send(&confirmed, window, cx)).ok();
                    });
                    true
                })
        });
    }

    fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let this = this.clone();
            alert
                .title("Discard this draft?")
                .description("It is deleted here and from the server's Drafts.")
                .ok_text("Discard")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("Keep editing")
                .show_cancel(true)
                .on_ok(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        let (account, id) = (this.draft.account, this.draft.id);
                        this.unkept = false;
                        this.unsaved_on_server = None;
                        this.mail
                            .update(cx, |mail, cx| mail.discard_draft(account, id, cx));
                        cx.emit(Closed);
                    })
                    .ok();
                    true
                })
        });
    }

    fn pick_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                this.update_in(cx, |this, window, cx| this.attach(paths, window, cx))
                    .ok();
            }
        })
        .detach();
    }

    fn attach(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        for path in paths {
            let name = path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => self.draft.attachments.push(AttachedFile {
                    path: path.display().to_string(),
                    name,
                    size: metadata.len(),
                }),
                Ok(_) => window
                    .push_notification(format!("{name} is a folder. Attach the files in it instead."), cx),
                Err(error) => window.push_notification(format!("{name} can't be attached: {error}"), cx),
            }
        }
        self.changed(cx);
    }

    fn remove_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.draft.attachments.len() {
            self.draft.attachments.remove(index);
            self.changed(cx);
        }
    }

    fn title(&self) -> &'static str {
        match self.draft.answers {
            None => "New message",
            Some((_, Answer::Reply)) => "Reply",
            Some((_, Answer::ReplyAll)) => "Reply all",
            Some((_, Answer::Forward)) => "Forward",
        }
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let space = cx.theme().spacing_tokens();
        let button = |id: &'static str, icon: IconName, label: &'static str, action: &dyn Action| {
            Button::new(id)
                .ghost()
                .small()
                .icon(Icon::new(icon))
                .accessibility_label(label)
                .tooltip_with_action(label, action, Some(KEY_CONTEXT))
        };
        h_flex()
            .px(space.xl)
            .pt(space.md)
            .gap(space.xs)
            .child(div().flex_1().text_role(TextRole::Title).child(self.title()))
            .child(
                button(
                    "compose-attach",
                    IconName::Paperclip,
                    "Attach files",
                    &AttachFiles,
                )
                .on_click(cx.listener(|this, _, window, cx| this.pick_files(window, cx))),
            )
            .child(
                button("compose-discard", IconName::Trash, "Discard draft", &Discard)
                    .on_click(cx.listener(|this, _, window, cx| this.discard(window, cx))),
            )
            .child(
                button(
                    "compose-close",
                    IconName::Close,
                    "Close and keep the draft",
                    &Close,
                )
                .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .child(
                Button::new("compose-send")
                    .primary()
                    .small()
                    .icon(Icon::new(IconName::Send))
                    .label("Send")
                    .tooltip_with_action("Send", &Send, Some(KEY_CONTEXT))
                    .on_click(cx.listener(|this, _, window, cx| this.send(&[], window, cx))),
            )
    }

    fn render_headers(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        let row = |label: &'static str, field: gpui_kit::AnyElement| {
            h_flex()
                .gap(space.sm)
                .items_start()
                .child(
                    div()
                        .w(theme::compose_label_width())
                        .flex_none()
                        .pt(space.sm)
                        .text_role(TextRole::Chrome)
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(field))
        };
        if !self.expanded {
            let draft = self.draft(cx);
            let names: Vec<String> = draft
                .to
                .iter()
                .chain(&draft.cc)
                .chain(&draft.bcc)
                .map(|address| address.name.clone().unwrap_or_else(|| address.email.clone()))
                .collect();
            let recipients = if names.is_empty() {
                "No recipients yet".to_owned()
            } else {
                names.join(", ")
            };
            let subject = match draft.subject.trim() {
                "" => "(no subject)".to_owned(),
                subject => subject.to_owned(),
            };
            return h_flex()
                .id("compose-header")
                .test_support()
                .mx(space.xl)
                .px(space.sm)
                .py(space.xs)
                .gap(space.sm)
                .rounded(theme.radius)
                .cursor_pointer()
                .hover(|style| style.bg(theme.list_hover))
                .text_role(TextRole::Chrome)
                .child(div().text_color(theme.muted_foreground).child("To"))
                .child(div().min_w_0().truncate().child(recipients))
                .child(div().text_color(theme.muted_foreground).child("·"))
                .child(div().flex_1().min_w_0().truncate().child(subject))
                .on_click(cx.listener(|this, _, window, cx| this.edit_recipients(window, cx)))
                .into_any_element();
        }
        v_flex()
            .px(space.xl)
            .gap(space.sm)
            .child(row("To", self.to.clone().into_any_element()))
            .child(row("Cc", self.cc.clone().into_any_element()))
            .child(row("Bcc", self.bcc.clone().into_any_element()))
            .child(row(
                "Subject",
                div()
                    .id("compose-subject")
                    .test_support()
                    .child(Input::new(&self.subject))
                    .into_any_element(),
            ))
            .into_any_element()
    }

    fn render_quote(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let quoted = self.draft.quoted.trim_start();
        if quoted.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        let shown: Vec<&str> = quoted.lines().take(QUOTE_LINES_SHOWN).collect();
        let more = quoted.lines().nth(QUOTE_LINES_SHOWN).is_some();
        Some(
            div()
                .id("compose-quote")
                .test_support()
                .flex_none()
                .max_h(theme::quote_height())
                .overflow_y_scroll()
                .p(space.sm)
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .text_role(TextRole::Chrome)
                .text_color(theme.muted_foreground)
                .child(shown.join("\n"))
                .when(more, |quote| quote.child("\u{2026}")),
        )
    }

    fn render_attachments(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.draft.attachments.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        let (note, too_large) = attachments_note(self.draft.attachments.len(), self.draft.attachments_size());
        let chips = self.draft.attachments.iter().enumerate().map(|(index, file)| {
            Attachment::new()
                .id(SharedString::from(format!("compose-attachment-{index}")))
                .small()
                .media(AttachmentMedia::new().child(Icon::new(IconName::File)))
                .content(
                    AttachmentContent::new()
                        .title(AttachmentTitle::new(file.name.clone()))
                        .description(AttachmentDescription::new(format_size(file.size))),
                )
                .tooltip(file.path.clone())
                .on_remove(cx.listener(move |this, _, _, cx| this.remove_attachment(index, cx)))
        });
        Some(
            v_flex()
                .px(space.xl)
                .gap(space.xs)
                .child(AttachmentGroup::new("compose-attachments").children(chips))
                .child(
                    div()
                        .id("compose-attachments-size")
                        .test_support()
                        .text_role(TextRole::Meta)
                        .text_color(if too_large {
                            theme.warning
                        } else {
                            theme.muted_foreground
                        })
                        .child(note),
                ),
        )
    }
}

impl Render for Compose {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let space = cx.theme().spacing_tokens();
        v_flex()
            .id("compose")
            .test_support()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .size_full()
            .gap(space.md)
            .pb(space.md)
            .on_action(cx.listener(|this, _: &Send, window, cx| this.send(&[], window, cx)))
            .on_action(cx.listener(|this, action: &Enter, window, cx| {
                if action.secondary {
                    this.send(&[], window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Close, _, cx| this.close(cx)))
            .on_action(cx.listener(|this, _: &Escape, _, cx| this.close(cx)))
            .on_action(cx.listener(|this, _: &AttachFiles, window, cx| this.pick_files(window, cx)))
            .on_action(cx.listener(|this, _: &Discard, window, cx| this.discard(window, cx)))
            .on_action(cx.listener(|this, _: &EditRecipients, window, cx| this.edit_recipients(window, cx)))
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.bg(cx.theme().drop_target))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.dragged_in = None;
                this.attach(paths.paths().to_vec(), window, cx);
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<ExternalPaths>, _, cx| {
                this.dragged_in = event
                    .bounds
                    .contains(&event.event.position)
                    .then(|| (event.bounds, event.drag(cx).paths().to_vec()));
            }))
            // GPUI drops only on a hovered element, and nothing is hovered while the last input was
            // a key. Files dragged in from another app move no pointer here, so after typing their
            // drop arrives as a mouse up outside.
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, window, cx| {
                    if let Some((bounds, paths)) = this.dragged_in.take()
                        && bounds.contains(&event.position)
                    {
                        cx.stop_active_drag(window);
                        this.attach(paths, window, cx);
                    }
                }),
            )
            .child(self.render_toolbar(cx))
            .child(self.render_headers(cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .px(space.xl)
                    .gap(space.md)
                    .child(
                        div()
                            .id("compose-body")
                            .test_support()
                            .flex_1()
                            .min_h_0()
                            .child(Textarea::new(&self.body).h_full()),
                    )
                    .children(self.render_quote(cx)),
            )
            .children(self.render_attachments(cx))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use engine::Address;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AnyWindowHandle, TestAppContext, WindowOptions};

    use super::*;

    fn draft() -> LocalDraft {
        LocalDraft {
            id: 1,
            account: AccountId(1),
            answers: None,
            from: Address {
                name: None,
                email: "ada@example.org".into(),
            },
            to: vec![Address {
                name: Some("Grace".into()),
                email: "grace@example.org".into(),
            }],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Slides".into(),
            text: "Here they are.".into(),
            quoted: String::new(),
            in_reply_to: None,
            references: Vec::new(),
            attachments: Vec::new(),
            sending: false,
        }
    }

    #[test]
    fn a_complete_draft_is_sent_without_asking() {
        assert_eq!(before_sending(&draft()), Ok(Vec::new()));
    }

    #[test]
    fn a_draft_without_recipients_or_with_a_wrong_address_is_not_sent() {
        let nobody = LocalDraft {
            to: Vec::new(),
            ..draft()
        };
        let wrong = LocalDraft {
            bcc: vec![Address {
                name: None,
                email: "grace at example.org".into(),
            }],
            ..draft()
        };
        assert_eq!(
            [before_sending(&nobody), before_sending(&wrong)],
            [
                Err("Add a recipient to send the message.".into()),
                Err("\u{201c}grace at example.org\u{201d} isn't an email address. Correct it to send the message.".into())
            ]
        );
    }

    #[test]
    fn an_empty_subject_and_a_mentioned_but_missing_attachment_are_asked_about_in_order() {
        let forgetful = LocalDraft {
            subject: " ".into(),
            text: "The slides are attached.".into(),
            ..draft()
        };
        let attached = LocalDraft {
            attachments: vec![AttachedFile {
                path: "/tmp/slides.pdf".into(),
                name: "slides.pdf".into(),
                size: 1,
            }],
            ..forgetful.clone()
        };
        assert_eq!(
            [before_sending(&forgetful), before_sending(&attached)],
            [
                Ok(vec![Check::NoSubject, Check::ForgottenAttachment]),
                Ok(vec![Check::NoSubject])
            ]
        );
    }

    /// A compose window on a new draft of the demo account, with grace@ typed in To.
    async fn typed_in(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        Entity<Mail>,
        AccountId,
        AnyWindowHandle,
        Entity<Compose>,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let directory = tempfile::tempdir().unwrap();
        let mail = cx
            .update(|cx| Mail::open(crate::Profile::scratch(directory.path()), cx))
            .unwrap();
        let account = mail.update(cx, |mail, cx| {
            let account = crate::demo::seed(mail.store_mut(), 0).unwrap();
            mail.reload(cx);
            account
        });
        let new = LocalDraft {
            account,
            to: Vec::new(),
            ..draft()
        };
        let shared = mail.clone();
        let opening = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| Compose::new(shared, new, window, cx))
            })
        });
        let (window, compose) = opening.await.expect("open the compose window");
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.input("grace@example.org", cx);
        })
        .unwrap();
        cx.run_until_parked();
        (directory, mail, account, window, compose)
    }

    /// The draft whose save to the server is queued, if any.
    fn queued_save(mail: &Entity<Mail>, account: AccountId, cx: &mut TestAppContext) -> Option<u64> {
        let next = mail.update(cx, |mail, _| mail.store().next_action(account).unwrap());
        match next.map(|queued| queued.action) {
            Some(engine::Action::AppendDraft { draft, .. }) => Some(draft),
            _ => None,
        }
    }

    #[gpui_kit::test]
    async fn escape_closes_the_pane_and_keeps_the_draft_here_and_on_the_server(cx: &mut TestAppContext) {
        let (_directory, mail, account, window, compose) = typed_in(cx).await;
        let closed = Rc::new(Cell::new(false));
        cx.update(|cx| {
            let closed = closed.clone();
            cx.subscribe(&compose, move |_, _: &Closed, _| closed.set(true))
                .detach();
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        let kept = mail.update(cx, |mail, _| mail.draft_for(account, None));
        assert_eq!(
            (
                closed.get(),
                kept.map(|kept| kept.to),
                queued_save(&mail, account, cx)
            ),
            (
                true,
                Some(vec![Address {
                    name: None,
                    email: "grace@example.org".into()
                }]),
                Some(1)
            )
        );
    }

    #[gpui_kit::test]
    async fn a_pause_in_typing_saves_the_draft_to_the_server(cx: &mut TestAppContext) {
        let (_directory, mail, account, _window, _compose) = typed_in(cx).await;
        let mut saves = Vec::new();
        for _ in 0..=PAUSE {
            cx.executor().advance_clock(AUTOSAVE);
            cx.run_until_parked();
            saves.push(queued_save(&mail, account, cx));
        }
        let mut expected = vec![None; PAUSE as usize];
        expected.push(Some(1));
        assert_eq!(saves, expected);
    }

    #[test]
    fn sizes_read_in_bytes_kilobytes_and_megabytes() {
        assert_eq!(
            [1, 999, 1_500, 20_000_001].map(format_size),
            ["1 byte", "999 bytes", "2 KB", "20.0 MB"]
        );
    }

    #[test]
    fn attachments_over_20_mb_in_total_warn() {
        assert_eq!(
            [attachments_note(1, 20_000_000), attachments_note(3, 20_000_001)],
            [
                ("1 file, 20.0 MB".to_owned(), false),
                (
                    "3 files, 20.0 MB in total. Many mail servers refuse messages over 20.0 MB.".to_owned(),
                    true
                ),
            ]
        );
    }
}
