//! The reader pane. HTML bodies are laid out by Blitz (`mail-render`) at the pane's width and
//! shown as images with a hotspot over each link, or as simplified Markdown when the user asks
//! for it or Blitz fails (ADR-0004). Plain-text bodies are shown as they are, a few thousand
//! bytes of lines at a time, so only the lines on screen are laid out and painted.

use std::borrow::Cow;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use engine::{AccountId, MailKey, MessageId};
use gpui_kit::assets::IconName;
use gpui_kit::base::Selectable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextView;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, ThemeStyled as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, KeyboardButton, ListAlignment, ListState, ObjectFit, ParentElement as _, Pixels, Render,
    RenderImage, Role, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, Task, TestSupportExt as _, Window, actions, canvas, div, img, list, point,
    prelude::FluentBuilder as _, px,
};
use image::{Frame, RgbaImage};
use mail_mime::SanitizedHtml;
use mail_render::{FailedRemote, Link, Remote, Session};

use crate::components::{BodyNotice, Density, EmptyState, MessageRow, ReaderHeader};
use crate::theme::{self, StyledText as _, TextRole};

actions!(
    reader,
    [
        ToggleRemoteContent,
        RetryRemoteContent,
        ToggleSimplified,
        /// Opens the message after the shown one in its thread.
        NextInThread,
        /// Opens the message before the shown one in its thread.
        PreviousInThread,
        LineUp,
        LineDown,
        PageUp,
        PageDown
    ]
);

pub(crate) const KEY_CONTEXT: &str = "Reader";

/// The most bytes of a plain-text body laid out as one piece.
const PIECE: usize = 4096;

/// How an HTML body is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyView {
    /// Laid out as the sender designed it.
    Original,
    /// Text, headings, lists and links only.
    Simplified,
}

/// A message's body, or why it isn't shown yet.
#[derive(Debug, Clone)]
pub enum Body {
    Fetching,
    /// Not downloaded, and there's no connection to download it on.
    Offline,
    Failed(SharedString),
    /// Downloaded, and being read.
    Preparing,
    Html(Arc<SanitizedHtml>),
    Text(SharedString),
    Empty,
}

impl Body {
    /// The readable part of a raw message: its HTML, sanitised, or else its plain text.
    pub fn parse(raw: &[u8]) -> Body {
        let message = mail_mime::parse(raw);
        if let Some(html) = message.html.as_deref() {
            return Body::Html(Arc::new(mail_mime::sanitize_html(html, &message.attachments)));
        }
        match message.text {
            Some(text) if !text.trim().is_empty() => Body::Text(text.into()),
            _ => Body::Empty,
        }
    }

    fn waiting(&self) -> bool {
        matches!(
            self,
            Body::Fetching | Body::Offline | Body::Failed(_) | Body::Preparing
        )
    }

    /// The sentence shown in place of a body that isn't here yet, or has no text.
    pub fn notice(&self) -> Option<SharedString> {
        let notice = match self {
            Body::Fetching => "Downloading the message…".into(),
            Body::Offline => "Not downloaded – you're offline.".into(),
            Body::Failed(error) => format!("The message didn't download: {error}").into(),
            Body::Empty => "This message has no text.".into(),
            Body::Preparing => "Rendering the message…".into(),
            Body::Html(_) | Body::Text(_) => return None,
        };
        Some(notice)
    }
}

/// What the reader shows for one message.
#[derive(Debug, Clone)]
pub struct OpenMessage {
    pub key: MailKey,
    /// Also names the reader's elements. Unlike a UID it belongs to this message alone, in every
    /// mailbox, so no other message takes over the body's scroll position.
    pub message: MessageId,
    pub subject: SharedString,
    pub sender: SharedString,
    pub date: SharedString,
    pub body: Body,
    /// The messages of its thread in the mailbox, oldest first, when there are several; the
    /// reader lists them above the message so each can be opened.
    pub thread: Vec<ThreadEntry>,
}

impl OpenMessage {
    fn id(&self) -> (MailKey, MessageId) {
        (self.key, self.message)
    }
}

/// A message of the shown thread, as the reader lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadEntry {
    pub message: MessageId,
    pub sender: SharedString,
    pub subject: SharedString,
    pub date: SharedString,
    pub unread: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderEvent {
    /// The user asked to download the shown message again after it failed.
    Retry { account: AccountId, message: MessageId },
    /// The user picked another message of the thread to read.
    Open(MessageId),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Viewport {
    width: f32,
    scale: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Target {
    key: MailKey,
    viewport: Viewport,
    remote: Remote,
}

struct Page {
    target: Target,
    width: f32,
    height: f32,
    bands: Vec<Band>,
    truncated: bool,
    links: Vec<Link>,
    failed_remote: FailedRemote,
}

struct Band {
    image: Arc<RenderImage>,
    top: f32,
    height: f32,
}

enum RemoteState {
    Blocked,
    Loading,
    Loaded,
    Failed(FailedRemote),
}

struct PlainText {
    text: SharedString,
    pieces: Rc<[Range<usize>]>,
    list: ListState,
}

impl PlainText {
    fn new(text: SharedString) -> PlainText {
        let pieces: Rc<[Range<usize>]> = pieces(&text).into();
        let list = ListState::new(pieces.len(), ListAlignment::Top, theme::plain_text_overdraw());
        PlainText { text, pieces, list }
    }
}

/// The selected message: its header, the remote content bar and its body.
pub struct Reader {
    message: Option<OpenMessage>,
    placeholder: SharedString,
    view: BodyView,
    remote: Remote,
    viewport: Option<Viewport>,
    page: Option<Page>,
    failure: Option<mail_render::Error>,
    markdown: Option<SharedString>,
    plain_text: Option<PlainText>,
    thread_scroll: ScrollHandle,
    markdown_in_flight: bool,
    _markdown: Option<Task<()>>,
    render_in_flight: Option<Target>,
    _render: Option<Task<()>>,
    session: Session,
    focus_handle: FocusHandle,
    scroll: ScrollHandle,
    link_focus: Vec<FocusHandle>,
    revealed_link: Option<usize>,
}

impl EventEmitter<ReaderEvent> for Reader {}

impl Reader {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            message: None,
            placeholder: "No message selected.".into(),
            view: BodyView::Original,
            remote: Remote::Blocked,
            viewport: None,
            page: None,
            failure: None,
            markdown: None,
            plain_text: None,
            thread_scroll: ScrollHandle::new(),
            markdown_in_flight: false,
            _markdown: None,
            render_in_flight: None,
            _render: None,
            session: Session::default(),
            focus_handle: cx.focus_handle().tab_stop(true),
            scroll: ScrollHandle::new(),
            link_focus: Vec::new(),
            revealed_link: None,
        }
    }

    /// Shows `message`, with its remote content blocked. Shown again, its thread is updated, and
    /// its body only if that was still on its way. A UID names one message only within one
    /// UIDVALIDITY, so a message under the same key but with another id is another message.
    pub fn show(&mut self, message: OpenMessage, cx: &mut Context<Self>) {
        if let Some(current) = self
            .message
            .as_mut()
            .filter(|current| current.id() == message.id())
        {
            current.thread = message.thread;
            cx.notify();
            if current.body.waiting() {
                current.body = message.body;
                self.update_body(cx);
            }
            return;
        }
        if let Some(at) = message
            .thread
            .iter()
            .position(|entry| entry.message == message.message)
        {
            self.thread_scroll.scroll_to_item(at);
        }
        self.message = Some(message);
        self.remote = Remote::Blocked;
        self.restart_session();
        self._render = None;
        self.render_in_flight = None;
        self.failure = None;
        self.markdown = None;
        self.plain_text = None;
        self.drop_page(cx);
        self.revealed_link = None;
        self.scroll = ScrollHandle::new();
        self.update_body(cx);
    }

    /// Puts `body` in place of the body of `message` under `key`, if that is still shown and its
    /// body still on its way.
    pub fn set_body(&mut self, key: MailKey, message: MessageId, body: Body, cx: &mut Context<Self>) {
        let shown = self.message.as_mut().filter(|shown| shown.id() == (key, message));
        if let Some(message) = shown.filter(|message| message.body.waiting()) {
            message.body = body;
            self.update_body(cx);
        }
    }

    /// Shows no message, just `placeholder`.
    pub fn clear(&mut self, placeholder: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.message = None;
        self.plain_text = None;
        self.placeholder = placeholder.into();
        self.drop_page(cx);
        self._render = None;
        self.render_in_flight = None;
        cx.notify();
    }

    /// Asks to open the message after the shown one in its thread, or with `next` false the one
    /// before it.
    pub fn open_in_thread(&mut self, next: bool, cx: &mut Context<Self>) {
        let Some(message) = &self.message else {
            return;
        };
        let thread = &message.thread;
        let Some(at) = thread.iter().position(|entry| entry.message == message.message) else {
            return;
        };
        let neighbour = if next {
            at.checked_add(1)
        } else {
            at.checked_sub(1)
        };
        if let Some(entry) = neighbour.and_then(|at| thread.get(at)) {
            cx.emit(ReaderEvent::Open(entry.message));
        }
    }

    /// The message on screen.
    pub fn key(&self) -> Option<MailKey> {
        self.message.as_ref().map(|message| message.key)
    }

    /// The message on screen, by key and id.
    pub fn shown(&self) -> Option<(MailKey, MessageId)> {
        self.message.as_ref().map(OpenMessage::id)
    }

    /// Whether the shown message's body is still on its way.
    pub fn waits_for_body(&self) -> bool {
        self.message
            .as_ref()
            .is_some_and(|message| message.body.waiting())
    }

    /// Whether a Blitz layout or a Markdown conversion is under way.
    pub fn rendering(&self) -> bool {
        self.render_in_flight.is_some() || self.markdown_in_flight
    }

    /// Flips remote content, but only while the remote content bar is on screen to show it.
    pub fn toggle_remote_content(&mut self, cx: &mut Context<Self>) {
        if !self.remote_bar_shown() {
            return;
        }
        self.remote = match self.remote {
            Remote::Blocked => Remote::Allowed,
            Remote::Allowed => Remote::Blocked,
        };
        self.restart_session();
        self.update_body(cx);
    }

    fn restart_session(&mut self) {
        self.session.cancel();
        self.session = Session::default();
    }

    /// Fetches the page's remote content again, after some of it failed to load.
    pub fn retry_remote_content(&mut self, cx: &mut Context<Self>) {
        if self.remote_bar_shown() && self.can_retry() {
            self.restart_session();
            self.update_body_with(true, cx);
        }
    }

    /// Some remote content failed for a reason other than the message's limits.
    fn can_retry(&self) -> bool {
        matches!(self.remote_content_state(), RemoteState::Failed(failed) if failed.over_limit < failed.total())
    }

    fn remote_bar_shown(&self) -> bool {
        self.view == BodyView::Original
            && self.failure.is_none()
            && self.html().is_some_and(|html| !html.remote_resources.is_empty())
    }

    fn remote_content_state(&self) -> RemoteState {
        let loaded = self
            .page
            .as_ref()
            .filter(|page| page.target.remote == Remote::Allowed);
        match (self.remote, loaded) {
            (Remote::Blocked, _) => RemoteState::Blocked,
            (Remote::Allowed, None) => RemoteState::Loading,
            (Remote::Allowed, Some(page))
                if page.failed_remote.total() > 0 && self.render_in_flight.is_some() =>
            {
                RemoteState::Loading
            }
            (Remote::Allowed, Some(page)) if page.failed_remote.total() > 0 => {
                RemoteState::Failed(page.failed_remote)
            }
            (Remote::Allowed, Some(_)) => RemoteState::Loaded,
        }
    }

    pub fn toggle_simplified(&mut self, cx: &mut Context<Self>) {
        self.view = match self.view {
            BodyView::Original => BodyView::Simplified,
            BodyView::Simplified => BodyView::Original,
        };
        self.update_body(cx);
    }

    pub fn view(&self) -> BodyView {
        self.view
    }

    pub fn remote(&self) -> Remote {
        self.remote
    }

    /// Whether the body on screen is a Blitz page, as opposed to Markdown or nothing yet.
    pub fn shows_page(&self) -> bool {
        self.page.is_some() && self.view == BodyView::Original && self.failure.is_none()
    }

    /// The sentence shown in place of the body, while there is no body to show.
    pub fn notice(&self) -> Option<SharedString> {
        let Some(message) = &self.message else {
            return Some(self.placeholder.clone());
        };
        match &message.body {
            Body::Html(_)
                if self.page.is_none() && self.view == BodyView::Original && self.failure.is_none() =>
            {
                Body::Preparing.notice()
            }
            body => body.notice(),
        }
    }

    fn html(&self) -> Option<Arc<SanitizedHtml>> {
        match &self.message.as_ref()?.body {
            Body::Html(html) => Some(html.clone()),
            _ => None,
        }
    }

    fn target(&self) -> Option<Target> {
        Some(Target {
            key: self.key()?,
            viewport: self.viewport?,
            remote: self.remote,
        })
    }

    fn set_viewport(&mut self, viewport: Viewport, cx: &mut Context<Self>) {
        if self.viewport != Some(viewport) {
            self.viewport = Some(viewport);
            self.update_body(cx);
        }
    }

    fn update_body(&mut self, cx: &mut Context<Self>) {
        self.update_body_with(false, cx);
    }

    fn update_body_with(&mut self, force: bool, cx: &mut Context<Self>) {
        cx.notify();
        if let Some(Body::Text(text)) = self.message.as_ref().map(|message| &message.body)
            && self.plain_text.is_none()
        {
            self.plain_text = Some(PlainText::new(text.clone()));
        }
        let Some(html) = self.html() else {
            return;
        };
        if self.view == BodyView::Simplified || self.failure.is_some() {
            if self.markdown.is_none() && !self.markdown_in_flight {
                self.markdown_in_flight = true;
                let shown = self.shown();
                let conversion = cx
                    .background_executor()
                    .spawn(async move { mail_render::to_markdown(&html.html) });
                self._markdown = Some(cx.spawn(async move |this, cx| {
                    let markdown = conversion.await;
                    this.update(cx, |this, cx| this.converted(shown, markdown, cx))
                        .ok();
                }));
            }
            return;
        }
        let Some(target) = self.target() else {
            return;
        };
        let page_is_current = self.page.as_ref().is_some_and(|page| page.target == target);
        let rendering_this_message = self
            .render_in_flight
            .is_some_and(|rendering| rendering.key == target.key);
        if (page_is_current && !force) || rendering_this_message {
            return;
        }
        self.render_in_flight = Some(target);
        let session = self.session.clone();
        let render = cx
            .background_executor()
            .spawn(async move { render_page(&html, target, &session) });
        self._render = Some(cx.spawn(async move |this, cx| {
            let page = render.await;
            this.update(cx, |this, cx| this.rendered(target, page, cx)).ok();
        }));
    }

    fn converted(
        &mut self,
        converted: Option<(MailKey, MessageId)>,
        markdown: String,
        cx: &mut Context<Self>,
    ) {
        self.markdown_in_flight = false;
        if converted == self.shown() {
            self.markdown = Some(markdown.into());
        } else {
            self.update_body(cx);
        }
        cx.notify();
    }

    fn rendered(
        &mut self,
        target: Target,
        page: Result<Option<Page>, mail_render::Error>,
        cx: &mut Context<Self>,
    ) {
        self.render_in_flight = None;
        let shows_this_content = self
            .target()
            .is_some_and(|now| (now.key, now.remote) == (target.key, target.remote));
        if shows_this_content {
            match page {
                Ok(Some(page)) => {
                    self.drop_page(cx);
                    let handles = self.link_focus.len().max(page.links.len());
                    self.link_focus
                        .resize_with(handles, || cx.focus_handle().tab_stop(true));
                    self.page = Some(page);
                }
                Ok(None) => {}
                Err(error) => self.failure = Some(error),
            }
        }
        self.update_body(cx);
    }

    fn scroll_by(&mut self, delta: Pixels, cx: &mut Context<Self>) {
        match &self.plain_text {
            Some(plain_text) => plain_text.list.scroll_by(delta),
            None => {
                let offset = self.scroll.offset();
                self.scroll.set_offset(point(offset.x, offset.y - delta));
            }
        }
        cx.notify();
    }

    fn page_height(&self, window: &Window) -> Pixels {
        let height = match &self.plain_text {
            Some(plain_text) => plain_text.list.viewport_bounds().size.height,
            None => self.scroll.bounds().size.height,
        };
        (height - window.line_height()).max(window.line_height())
    }

    fn drawn_link_count(&self) -> usize {
        match &self.page {
            Some(page) if self.shows_page() => page.links.len(),
            _ => 0,
        }
    }

    /// GPUI dispatches keys from the window root when the focused handle isn't drawn, which
    /// skips the Inbox and Reader key contexts.
    fn refocus_body_if_focused_link_hidden(&self, window: &mut Window, cx: &mut App) {
        let hidden = &self.link_focus[self.drawn_link_count()..];
        if hidden.iter().any(|focus| focus.is_focused(window)) {
            window.focus(&self.focus_handle, cx);
        }
    }

    fn reveal_focused_link(&mut self, window: &Window) {
        let focused = self.link_focus.iter().position(|focus| focus.is_focused(window));
        if focused == self.revealed_link {
            return;
        }
        self.revealed_link = focused;
        let rect = focused.and_then(|ix| self.page.as_ref()?.links.get(ix)?.rects.first().copied());
        if let Some(rect) = rect {
            let offset = self.scroll.offset();
            let room = window.line_height();
            let top = revealed_scroll_top(
                -offset.y,
                self.scroll.bounds().size.height,
                px(rect.y) - room,
                px(rect.y + rect.height) + room,
            );
            self.scroll.set_offset(point(offset.x, -top));
        }
    }

    /// GPUI keeps an image in its atlas until told to drop it.
    fn drop_page(&mut self, cx: &mut App) {
        for band in self.page.take().into_iter().flat_map(|page| page.bands) {
            cx.drop_image(band.image, None);
        }
    }

    fn render_header(&self, message: &OpenMessage, cx: &Context<Self>) -> impl IntoElement {
        let simplified = self.view == BodyView::Simplified;
        let space = cx.theme().spacing_tokens();
        h_flex()
            .flex_wrap()
            .items_start()
            .gap(space.sm)
            .px(space.xl)
            .pt(space.xl)
            .pb(space.md)
            .child(
                div()
                    .flex_1()
                    .min_w(theme::reader_wrap_width())
                    .child(ReaderHeader::new(
                        message.subject.clone(),
                        message.sender.clone(),
                        message.date.clone(),
                    )),
            )
            .when(matches!(message.body, Body::Html(_)), |row| {
                row.child(
                    Button::new("toggle-simplified")
                        .ghost()
                        .small()
                        .icon(Icon::new(IconName::FileText))
                        .label("Simplified")
                        .selected(simplified)
                        .toggled(simplified)
                        .tooltip_with_action(
                            "Show the message as simplified text",
                            &ToggleSimplified,
                            Some(crate::inbox::WINDOW_KEY_CONTEXT),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_simplified(cx))),
                )
            })
    }

    fn render_thread(&self, message: &OpenMessage, cx: &Context<Self>) -> Option<impl IntoElement> {
        if message.thread.len() < 2 {
            return None;
        }
        let space = cx.theme().spacing_tokens();
        let rows = message.thread.iter().map(|entry| {
            let id = entry.message;
            MessageRow::new(entry.sender.clone(), entry.subject.clone(), entry.date.clone())
                .unread(entry.unread)
                .density(Density::Compact)
                .list_item(("thread-message", id.0), cx)
                .selected(id == message.message)
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(ReaderEvent::Open(id))))
        });
        Some(
            div()
                .relative()
                .flex_shrink_0()
                .mx(space.xl)
                .mt(space.md)
                .child(
                    v_flex()
                        .id("thread")
                        .max_h(theme::thread_list_height())
                        .overflow_y_scroll()
                        .track_scroll(&self.thread_scroll)
                        .children(rows),
                )
                .vertical_scrollbar(&self.thread_scroll),
        )
    }

    fn render_remote_bar(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        if !self.remote_bar_shown() {
            return None;
        }
        let state = self.remote_content_state();
        let text: Cow<str> = match state {
            RemoteState::Blocked => "Remote images and styles are blocked.".into(),
            RemoteState::Loading => "Loading remote content…".into(),
            RemoteState::Loaded => "Remote images and styles are loaded.".into(),
            RemoteState::Failed(failed) => failed_text(failed).into(),
        };
        let action = match state {
            RemoteState::Blocked => "Load remote content",
            _ => "Block remote content",
        };
        let theme = cx.theme();
        let space = theme.spacing_tokens();
        Some(
            h_flex()
                .flex_wrap()
                .mx(space.xl)
                .mb(space.md)
                .pl(space.md)
                .pr(space.xs)
                .py(space.xs)
                .gap(space.sm)
                .rounded(theme.radius)
                .bg(theme.muted)
                .text_role(TextRole::Chrome)
                .text_color(theme.muted_foreground)
                .child(Icon::new(IconName::ImageOff).small())
                .child(div().flex_1().min_w(theme::reader_wrap_width()).child(text))
                .when(self.can_retry(), |bar| {
                    bar.child(
                        Button::new("retry-remote-content")
                            .ghost()
                            .small()
                            .label("Retry")
                            .tooltip_with_action(
                                "Retry loading remote content",
                                &RetryRemoteContent,
                                Some(crate::inbox::WINDOW_KEY_CONTEXT),
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.retry_remote_content(cx))),
                    )
                })
                .child(
                    Button::new("toggle-remote-content")
                        .ghost()
                        .small()
                        .label(action)
                        .tooltip_with_action(
                            action,
                            &ToggleRemoteContent,
                            Some(crate::inbox::WINDOW_KEY_CONTEXT),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_remote_content(cx))),
                ),
        )
    }

    fn render_body(&self, message: &OpenMessage, window: &Window, cx: &Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let space = cx.theme().spacing_tokens();
        let id = message.message.0;
        if let Some(notice) = self.notice() {
            let notice = BodyNotice::new(("body-notice", id), notice);
            if !matches!(message.body, Body::Failed(_)) {
                return notice.into_any_element();
            }
            let retry = ReaderEvent::Retry {
                account: message.key.account,
                message: message.message,
            };
            return notice
                .on_retry(cx.listener(move |_, _, _, cx| cx.emit(retry)))
                .into_any_element();
        }
        if let (BodyView::Simplified, _) | (_, Some(_)) = (self.view, &self.failure) {
            let markdown = self.markdown.clone().unwrap_or_default();
            return v_flex()
                .w_full()
                .max_w(theme::reader_text_width())
                .gap(space.md)
                .when(self.failure.is_some(), |body| {
                    body.child(
                        div()
                            .text_role(TextRole::Chrome)
                            .text_color(muted)
                            .child("The original layout couldn't be shown, so this is the simplified text."),
                    )
                })
                .child(
                    div()
                        .id(("simplified-text", id))
                        .child(
                            TextView::markdown(("markdown", id), markdown)
                                .selectable(true)
                                .link(|link, _| {
                                    mail_render::opens_externally(&link.url).then(|| link.clone())
                                }),
                        )
                        .test_support(),
                )
                .into_any_element();
        }
        match &self.page {
            Some(page) => v_flex()
                .gap(space.md)
                .child(render_page_element(page, id, &self.link_focus, window, cx))
                .when(page.truncated, |body| {
                    body.child(
                        div()
                            .id(("truncated-notice", id))
                            .text_role(TextRole::Chrome)
                            .text_color(muted)
                            .child("This message is too long to show in full. Switch to the simplified text (V) to read all of it.")
                            .test_support(),
                    )
                })
                .into_any_element(),
            None => div().into_any_element(),
        }
    }
}

impl Focusable for Reader {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Reader {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(message) = self.message.clone() else {
            return v_flex()
                .flex_1()
                .min_w_0()
                .child(EmptyState::new(self.placeholder.clone()));
        };
        let space = cx.theme().spacing_tokens();
        let reader = cx.entity().downgrade();
        let viewport = self.viewport;
        let width_probe = canvas(
            move |bounds, window, cx| {
                let measured = Viewport {
                    width: f32::from(bounds.size.width).floor(),
                    scale: window.scale_factor(),
                };
                if viewport != Some(measured) {
                    cx.defer(move |cx| {
                        reader
                            .update(cx, |reader, cx| reader.set_viewport(measured, cx))
                            .ok();
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let id = message.message.0;
        self.refocus_body_if_focused_link_hidden(window, cx);
        self.reveal_focused_link(window);
        let body_focus_visible = self.focus_handle.is_focused(window) && window.last_input_was_keyboard();
        let body = div()
            .id(("message-body", id))
            .test_support()
            .track_focus(&self.focus_handle)
            .key_context(KEY_CONTEXT)
            .role(Role::Document)
            .aria_label(message.subject.clone())
            .on_action(cx.listener(|this, _: &LineUp, window, cx| {
                this.scroll_by(-window.line_height(), cx);
            }))
            .on_action(cx.listener(|this, _: &LineDown, window, cx| {
                this.scroll_by(window.line_height(), cx);
            }))
            .on_action(cx.listener(|this, _: &PageUp, window, cx| {
                this.scroll_by(-this.page_height(window), cx);
            }))
            .on_action(cx.listener(|this, _: &PageDown, window, cx| {
                this.scroll_by(this.page_height(window), cx);
            }))
            .size_full();
        let body = match &self.plain_text {
            Some(plain_text) => body.child(render_plain_text(plain_text, id, cx)),
            None => body.overflow_y_scroll().track_scroll(&self.scroll).child(
                div().px(space.xl).pb(space.xl).child(
                    div()
                        .id(("message-content", id))
                        .relative()
                        .w_full()
                        .child(width_probe)
                        .child(self.render_body(&message, window, cx))
                        .test_support(),
                ),
            ),
        };
        v_flex()
            .flex_1()
            .h_full()
            .min_w_0()
            .min_h_0()
            .children(self.render_thread(&message, cx))
            .child(self.render_header(&message, cx))
            .children(self.render_remote_bar(cx))
            .child(
                v_flex()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(body)
                    .when(body_focus_visible, |frame| {
                        frame.child(
                            div()
                                .absolute()
                                .inset_0()
                                .border_1()
                                .border_color(cx.theme().ring),
                        )
                    })
                    .when(self.plain_text.is_none(), |frame| {
                        frame.vertical_scrollbar(&self.scroll)
                    }),
            )
    }
}

fn render_plain_text(plain_text: &PlainText, id: u64, cx: &App) -> impl IntoElement {
    let space = cx.theme().spacing_tokens();
    let (text, pieces) = (plain_text.text.clone(), plain_text.pieces.clone());
    let lines = list(plain_text.list.clone(), move |index, _, _| {
        let piece = pieces.get(index).cloned().unwrap_or_default();
        div()
            .id(("text-piece", index))
            .w_full()
            .max_w(theme::reader_text_width())
            .text_role(TextRole::Reader)
            .child(SharedString::from(text[piece].to_owned()))
            .test_support()
            .into_any_element()
    })
    .size_full()
    .px(space.xl)
    .pb(space.xl);
    div()
        .id(("plain-text", id))
        .relative()
        .size_full()
        .child(lines)
        .vertical_scrollbar(&plain_text.list)
        .test_support()
}

/// `text` cut into pieces of whole lines, each at most [`PIECE`] bytes, without the line break
/// between two pieces. A longer line is cut where a piece fills up.
fn pieces(text: &str) -> Vec<Range<usize>> {
    let mut pieces = Vec::new();
    let mut piece: Option<Range<usize>> = None;
    let mut start = 0;
    for line in text.split('\n') {
        let mut line = start..start + line.len();
        start = line.end + 1;
        if let Some(open) = &mut piece {
            if line.end - open.start <= PIECE {
                open.end = line.end;
                continue;
            }
            pieces.extend(piece.take());
        }
        while line.len() > PIECE {
            let cut = text.floor_char_boundary(line.start + PIECE);
            pieces.push(line.start..cut);
            line.start = cut;
        }
        piece = Some(line);
    }
    pieces.extend(piece);
    pieces
}

fn revealed_scroll_top(scroll_top: Pixels, height: Pixels, top: Pixels, bottom: Pixels) -> Pixels {
    if top < scroll_top {
        top
    } else if bottom > scroll_top + height {
        (bottom - height).min(top)
    } else {
        scroll_top
    }
}

fn render_page_element(
    page: &Page,
    id: u64,
    link_focus: &[FocusHandle],
    window: &Window,
    cx: &App,
) -> impl IntoElement {
    let hotspots = page
        .links
        .iter()
        .zip(link_focus)
        .flat_map(|(link, focus)| {
            let focus_visible = focus.is_focused(window) && window.last_input_was_keyboard();
            link.rects.iter().enumerate().map(move |(rect_index, rect)| {
                (link, (rect_index == 0).then_some(focus), focus_visible, rect)
            })
        })
        .enumerate()
        .map(|(index, (link, focus, focus_visible, rect))| {
            let href = link.href.clone();
            let tooltip = SharedString::from(link.href.clone());
            let label = if link.text.is_empty() {
                link.href.clone()
            } else {
                link.text.clone()
            };
            div()
                .id(("link", index))
                .test_support()
                .when_some(focus, |hotspot, focus| hotspot.track_focus(focus))
                .absolute()
                .left(px(rect.x))
                .top(px(rect.y))
                .w(px(rect.width))
                .h(px(rect.height))
                .cursor_pointer()
                .role(Role::Link)
                .aria_label(label)
                .when(focus_visible, |hotspot| hotspot.focus_ring_style(window, cx))
                .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                .on_click(move |event, _, cx| {
                    if !matches!(event, ClickEvent::Keyboard(click) if click.button == KeyboardButton::Space)
                    {
                        cx.open_url(&href);
                    }
                })
        });
    div()
        .relative()
        .w(px(page.width))
        .h(px(page.height))
        .child(
            div()
                .id(("page", id))
                .relative()
                .size_full()
                .rounded(cx.theme().radius)
                .overflow_hidden()
                .children(page.bands.iter().map(|band| {
                    img(band.image.clone())
                        .absolute()
                        .left_0()
                        .top(px(band.top))
                        .w(px(page.width))
                        .h(px(band.height))
                        .object_fit(ObjectFit::Fill)
                }))
                .test_support(),
        )
        .children(hotspots)
}

fn failed_text(failed: FailedRemote) -> String {
    let total = failed.total();
    let items = match total {
        1 => "1 remote item".to_owned(),
        _ => format!("{total} remote items"),
    };
    let were = if total == 1 { "was" } else { "were" };
    match failed {
        FailedRemote { unreachable, .. } if unreachable == total => {
            format!("{items} could not be reached. Check your connection, then retry.")
        }
        FailedRemote { refused, .. } if refused == total => format!("The server refused {items}."),
        FailedRemote { over_limit, .. } if over_limit == total => {
            format!("{items} {were} over this message's limits and {were} not loaded.")
        }
        FailedRemote {
            unreachable,
            refused,
            over_limit,
        } => {
            let reasons: Vec<String> = [
                (unreachable, "unreachable"),
                (refused, "refused"),
                (over_limit, "over the limits"),
            ]
            .into_iter()
            .filter(|&(count, _)| count > 0)
            .map(|(count, why)| format!("{count} {why}"))
            .collect();
            format!("{items} did not load: {}.", reasons.join(", "))
        }
    }
}

fn render_page(
    html: &SanitizedHtml,
    target: Target,
    session: &Session,
) -> Result<Option<Page>, mail_render::Error> {
    let Viewport { width, scale } = target.viewport;
    let Some(page) = mail_render::render(html, width, scale, target.remote, session)? else {
        return Ok(None);
    };
    let mut top = 0.;
    let bands = page
        .bands
        .into_iter()
        .map(|band| {
            let height = band.height as f32 / scale;
            let image = render_image(band)?;
            let band = Band { image, top, height };
            top += height;
            Some(band)
        })
        .collect::<Option<_>>()
        .ok_or_else(|| mail_render::Error("a band's pixels don't match its size".into()))?;
    Ok(Some(Page {
        target,
        width: page.width,
        height: page.height,
        bands,
        truncated: page.truncated,
        links: page.links,
        failed_remote: page.failed_remote,
    }))
}

/// GPUI's images are BGRA.
fn render_image(band: mail_render::Band) -> Option<Arc<RenderImage>> {
    let mut pixels = band.rgba;
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let image = RgbaImage::from_raw(band.width, band.height, pixels)?;
    Some(Arc::new(RenderImage::new([Frame::new(image)])))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use engine::{MailboxId, Uid};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Bounds, Entity, InputEvent as _, ScrollDelta, ScrollEvent,
        TestAppContext, WindowBounds, WindowOptions, point,
    };

    use super::*;

    const VIEWPORT: Viewport = Viewport {
        width: 600.,
        scale: 1.,
    };

    fn key(uid: u32) -> MailKey {
        MailKey {
            account: AccountId(1),
            mailbox: MailboxId(1),
            uid: Uid::new(uid).unwrap(),
        }
    }

    fn message(uid: u32, body: Body) -> OpenMessage {
        OpenMessage {
            key: key(uid),
            message: MessageId(uid.into()),
            subject: "Weekly Digest".into(),
            sender: "Example News".into(),
            date: "18:00".into(),
            body,
            thread: Vec::new(),
        }
    }

    /// Corpus newsletter `index` (0 to 4) as message `index + 1`.
    fn newsletter(index: usize) -> OpenMessage {
        message(index as u32 + 1, Body::parse(crate::demo::NEWSLETTERS[index]))
    }

    fn html(uid: u32, html: &str, remote_resources: Vec<String>) -> OpenMessage {
        let html = SanitizedHtml {
            html: html.to_owned(),
            remote_resources,
        };
        message(uid, Body::Html(Arc::new(html)))
    }

    fn missing_image_server() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/pixel.png", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                let _ = stream.read(&mut [0; 4096]);
                let _ = stream
                    .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            }
        });
        (url, requests)
    }

    async fn open_reader(cx: &mut TestAppContext, message: OpenMessage) -> (AnyWindowHandle, Entity<Reader>) {
        let opening = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|cx| {
                    let mut reader = Reader::new(cx);
                    reader.show(message, cx);
                    reader
                })
            })
        });
        let (window, reader) = opening.await.expect("open the reader window");
        for _ in 0..4 {
            cx.run_until_parked();
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .unwrap();
        }
        (window, reader)
    }

    struct InboxWindow {
        _directory: tempfile::TempDir,
        window: AnyWindowHandle,
        reader: Entity<Reader>,
        requests: Arc<AtomicUsize>,
    }

    impl InboxWindow {
        /// The demo Inbox, its reader showing a message whose one remote image fails to load.
        async fn open(cx: &mut TestAppContext) -> InboxWindow {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::init(cx);
            });
            let directory = tempfile::tempdir().unwrap();
            let profile = crate::Profile::scratch(directory.path());
            let mut store = mail_store::Store::open(&profile.database, &profile.key).unwrap();
            crate::demo::seed(&mut store, 0).unwrap();
            drop(store);
            let mail = cx.update(|cx| crate::Mail::open(profile, cx)).unwrap();
            let opening = cx.update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| crate::Inbox::new(mail, window, cx))
                })
            });
            let (window, inbox) = opening.await.expect("open the inbox window");
            cx.run_until_parked();
            let (url, requests) = missing_image_server();
            let reader = cx.update(|cx| inbox.read(cx).reader().clone());
            reader.update(cx, |reader, cx| {
                reader.show(
                    html(
                        999_999,
                        r#"<img src="remote:0" width="40" height="40">"#,
                        vec![url],
                    ),
                    cx,
                )
            });
            InboxWindow {
                _directory: directory,
                window,
                reader,
                requests,
            }
        }

        fn press(&self, key: &str, cx: &mut TestAppContext) -> Remote {
            cx.update_window(self.window, |_, window, cx| {
                window.render_frame(cx);
                window.press(key, cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update(|cx| self.reader.read(cx).remote())
        }
    }

    #[gpui_kit::test]
    async fn pressing_i_toggles_remote_content_when_the_bar_is_shown(cx: &mut TestAppContext) {
        let inbox = InboxWindow::open(cx).await;
        let allowed = inbox.press("i", cx);
        let blocked = inbox.press("i", cx);
        assert_eq!((allowed, blocked), (Remote::Allowed, Remote::Blocked));
    }

    #[gpui_kit::test]
    async fn pressing_shift_i_retries_remote_content_that_failed(cx: &mut TestAppContext) {
        let inbox = InboxWindow::open(cx).await;
        inbox.press("i", cx);
        let failed = inbox.requests.load(Ordering::SeqCst);
        let remote = inbox.press("shift-i", cx);
        assert_eq!(
            (failed, inbox.requests.load(Ordering::SeqCst), remote),
            (1, 2, Remote::Allowed)
        );
    }

    async fn click_simplified_link(cx: &mut TestAppContext, href: &str) -> Option<String> {
        let opening = cx.update(|cx| {
            let message = html(
                1,
                &format!(r#"<p><a href="{href}">Verify your account</a></p>"#),
                Vec::new(),
            );
            gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|cx| {
                    let mut reader = Reader::new(cx);
                    reader.show(message, cx);
                    reader.toggle_simplified(cx);
                    reader
                })
            })
        });
        let (window, _) = opening.await.expect("open the reader window");
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .unwrap();
        }
        cx.update_window(window, |_, window, cx| {
            let space = cx.theme().spacing_tokens();
            window.click_at(("simplified-text", 1u64), point(space.xs, space.sm), cx)
        })
        .unwrap();
        cx.opened_url()
    }

    #[gpui_kit::test]
    async fn the_simplified_text_opens_only_web_and_mail_links(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let ssh = click_simplified_link(cx, "ssh://attacker.example").await;
        let https = click_simplified_link(cx, "https://example.com/").await;
        assert_eq!((ssh, https.as_deref()), (None, Some("https://example.com/")));
    }

    fn revealed(scroll_top: f32, height: f32, top: f32, bottom: f32) -> f32 {
        f32::from(revealed_scroll_top(
            px(scroll_top),
            px(height),
            px(top),
            px(bottom),
        ))
    }

    #[test]
    fn a_visible_link_keeps_the_scroll_position() {
        assert_eq!(revealed(100., 500., 200., 220.), 100.);
    }

    #[test]
    fn a_link_above_the_viewport_scrolls_to_its_top() {
        assert_eq!(revealed(100., 500., 40., 60.), 40.);
    }

    #[test]
    fn a_link_below_the_viewport_scrolls_until_its_bottom_shows() {
        assert_eq!(revealed(100., 500., 900., 920.), 420.);
    }

    #[test]
    fn a_link_taller_than_the_viewport_shows_its_top() {
        assert_eq!(revealed(0., 500., 900., 1600.), 900.);
    }

    const FAR_APART_LINKS: &str = r#"<p><a href="https://example.com/near">Near</a></p>
        <div style="height:1500px"></div>
        <p><a href="https://example.com/far">Far</a></p>"#;

    async fn focused_reader(cx: &mut TestAppContext, html: &str) -> AnyWindowHandle {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let (window, reader) = open_reader(cx, self::html(1, html, Vec::new())).await;
        cx.update_window(window, |_, window, cx| {
            reader.focus_handle(cx).focus(window, cx);
            window.render_frame(cx);
        })
        .unwrap();
        window
    }

    #[gpui_kit::test]
    async fn tabbing_to_a_link_below_the_fold_scrolls_it_into_view(cx: &mut TestAppContext) {
        let window = focused_reader(cx, FAR_APART_LINKS).await;
        let (focused, visible) = cx
            .update_window(window, |_, window, cx| {
                window.press("tab", cx);
                window.press("tab", cx);
                let body = window.find(("message-body", 1u64)).bounds();
                let far = window.find(("link", 1usize));
                let far_bounds = far.bounds();
                (
                    far.focused(),
                    far_bounds.top() >= body.top() && far_bounds.bottom() <= body.bottom(),
                )
            })
            .unwrap();
        assert_eq!((focused, visible), (Some(true), true));
    }

    #[gpui_kit::test]
    async fn space_on_a_focused_link_scrolls_instead_of_opening_it(cx: &mut TestAppContext) {
        let window = focused_reader(cx, FAR_APART_LINKS).await;
        let (before, after) = cx
            .update_window(window, |_, window, cx| {
                window.press("tab", cx);
                let before = window.find(("link", 0usize)).bounds().top();
                window.press("space", cx);
                (before, window.find(("link", 0usize)).bounds().top())
            })
            .unwrap();
        assert_eq!((cx.opened_url(), after < before), (None, true));
    }

    fn shown(cx: &mut TestAppContext, reader: &Entity<Reader>) -> Option<Target> {
        cx.update(|cx| reader.read(cx).page.as_ref().map(|page| page.target))
    }

    #[test]
    fn pages_cut_by_the_pixel_cap_are_marked_truncated_at_scale_1_and_2() {
        let html = SanitizedHtml {
            html: r#"<div style="height:90000px"></div>"#.to_owned(),
            remote_resources: Vec::new(),
        };
        let truncated = |scale| {
            let target = Target {
                key: key(1),
                viewport: Viewport { width: 300., scale },
                remote: Remote::Blocked,
            };
            render_page(&html, target, &Session::default())
                .unwrap()
                .unwrap()
                .truncated
        };
        assert_eq!((truncated(1.), truncated(2.)), (true, true));
    }

    #[gpui_kit::test]
    async fn a_truncated_page_shows_a_notice(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _) = open_reader(cx, html(1, r#"<div style="height:90000px"></div>"#, Vec::new())).await;
        let notice = cx
            .update_window(window, |_, window, _| {
                window.try_find(("truncated-notice", 1u64)).is_some()
            })
            .unwrap();
        assert!(notice);
    }

    #[gpui_kit::test]
    async fn plain_text_messages_show_their_text(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let raw = b"Content-Type: text/plain; charset=utf-8\r\n\r\nSee you on Thursday.\r\n";
        let (window, _) = open_reader(cx, message(7, Body::parse(raw))).await;
        let text = cx
            .update_window(window, |_, window, _| {
                window.try_find(("plain-text", 7u64)).is_some()
            })
            .unwrap();
        assert!(text);
    }

    #[test]
    fn a_message_with_html_is_read_as_html() {
        assert!(matches!(Body::parse(crate::demo::NEWSLETTERS[0]), Body::Html(_)));
    }

    #[test]
    fn a_message_without_text_is_empty() {
        let raw = b"Content-Type: text/plain\r\n\r\n  \r\n";
        assert!(matches!(Body::parse(raw), Body::Empty));
    }

    #[gpui_kit::test]
    async fn each_waiting_body_says_why(cx: &mut TestAppContext) {
        let reader = cx.new(Reader::new);
        let mut notices = Vec::new();
        let bodies = [
            Body::Fetching,
            Body::Offline,
            Body::Failed("timed out".into()),
            Body::Preparing,
            Body::Empty,
        ];
        for (uid, body) in (1..).zip(bodies) {
            reader.update(cx, |reader, cx| reader.show(message(uid, body), cx));
            notices.push(cx.update(|cx| reader.read(cx).notice().unwrap()));
        }
        assert_eq!(
            notices,
            [
                "Downloading the message…",
                "Not downloaded – you're offline.",
                "The message didn't download: timed out",
                "Rendering the message…",
                "This message has no text.",
            ]
        );
    }

    #[gpui_kit::test]
    async fn a_body_that_arrives_replaces_the_waiting_state(cx: &mut TestAppContext) {
        let reader = cx.new(Reader::new);
        reader.update(cx, |reader, cx| {
            reader.show(message(1, Body::Fetching), cx);
            reader.show(message(1, Body::Text("Hello".into())), cx);
        });
        assert_eq!(cx.update(|cx| reader.read(cx).notice()), None);
    }

    #[gpui_kit::test]
    async fn a_parsed_body_replaces_only_a_body_still_on_its_way(cx: &mut TestAppContext) {
        let reader = cx.new(Reader::new);
        let notices = reader.update(cx, |reader, cx| {
            reader.show(message(1, Body::Preparing), cx);
            reader.set_body(key(1), MessageId(1), Body::Text("Hello".into()), cx);
            let arrived = reader.notice();
            reader.set_body(key(1), MessageId(1), Body::Empty, cx);
            reader.set_body(key(2), MessageId(2), Body::Empty, cx);
            (arrived, reader.notice())
        });
        assert_eq!(notices, (None, None));
    }

    /// After a UIDVALIDITY change the server may give its UIDs to other messages.
    fn renumbered(uid: u32, stored: u64, subject: &str, body: Body) -> OpenMessage {
        OpenMessage {
            message: MessageId(stored),
            subject: subject.to_owned().into(),
            ..message(uid, body)
        }
    }

    #[gpui_kit::test]
    async fn another_message_under_the_uid_on_screen_replaces_it(cx: &mut TestAppContext) {
        let reader = cx.new(Reader::new);
        reader.update(cx, |reader, cx| {
            reader.show(renumbered(1, 1, "Lunch", Body::Text("Noon?".into())), cx);
            reader.show(renumbered(1, 2, "Invoice", Body::Fetching), cx);
        });
        let shown = cx.update(|cx| {
            let reader = reader.read(cx);
            let message = reader.message.as_ref().unwrap();
            (message.message, message.subject.clone(), reader.waits_for_body())
        });
        assert_eq!(shown, (MessageId(2), "Invoice".into(), true));
    }

    #[gpui_kit::test]
    async fn a_body_parsed_for_another_message_under_the_same_uid_is_dropped(cx: &mut TestAppContext) {
        let reader = cx.new(Reader::new);
        let waiting = reader.update(cx, |reader, cx| {
            reader.show(renumbered(1, 2, "Invoice", Body::Preparing), cx);
            reader.set_body(key(1), MessageId(1), Body::Text("Noon?".into()), cx);
            reader.waits_for_body()
        });
        assert!(waiting);
    }

    fn entry(uid: u32, unread: bool) -> ThreadEntry {
        ThreadEntry {
            message: MessageId(uid.into()),
            sender: "Ada Lovelace".into(),
            subject: "Lunch".into(),
            date: "12:00".into(),
            unread,
        }
    }

    #[gpui_kit::test]
    async fn the_thread_is_listed_and_kept_up_to_date_while_its_message_is_shown(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let mut shown = message(2, Body::Text("Hello".into()));
        shown.thread = vec![entry(1, true), entry(2, false)];
        let (window, reader) = open_reader(cx, shown.clone()).await;
        shown.thread[0].unread = false;
        shown.body = Body::Fetching;
        reader.update(cx, |reader, cx| reader.show(shown, cx));
        let thread = cx.update(|cx| {
            let message = reader.read(cx).message.clone().unwrap();
            (message.thread[0].unread, message.body.waiting())
        });
        let listed = cx
            .update_window(window, |_, window, _| {
                window.try_find(("thread-message", 1u64)).is_some()
            })
            .unwrap();
        assert_eq!((thread, listed), ((false, false), true));
    }

    #[gpui_kit::test]
    async fn clicking_a_message_of_the_thread_asks_to_open_it(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let mut shown = message(2, Body::Text("Hello".into()));
        shown.thread = vec![entry(1, true), entry(2, false)];
        let (window, reader) = open_reader(cx, shown).await;
        let opened = Rc::new(Cell::new(None));
        cx.update(|cx| {
            let opened = opened.clone();
            cx.subscribe(&reader, move |_, event: &ReaderEvent, _| opened.set(Some(*event)))
                .detach();
        });
        cx.update_window(window, |_, window, cx| window.click(("thread-message", 1u64), cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(opened.get(), Some(ReaderEvent::Open(MessageId(1))));
    }

    #[gpui_kit::test]
    async fn a_shown_body_is_kept_when_the_same_message_is_shown_again(cx: &mut TestAppContext) {
        let reader = cx.new(Reader::new);
        reader.update(cx, |reader, cx| {
            reader.show(message(1, Body::Text("Hello".into())), cx);
            reader.show(message(1, Body::Fetching), cx);
        });
        assert!(!cx.update(|cx| reader.read(cx).waits_for_body()));
    }

    #[gpui_kit::test]
    async fn retry_asks_for_the_shown_message_again(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, reader) = open_reader(cx, message(3, Body::Failed("timed out".into()))).await;
        let retried = Rc::new(Cell::new(None));
        cx.update(|cx| {
            let retried = retried.clone();
            cx.subscribe(&reader, move |_, event: &ReaderEvent, _| {
                retried.set(Some(*event))
            })
            .detach();
        });
        cx.update_window(window, |_, window, cx| window.click("retry-download", cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            retried.get(),
            Some(ReaderEvent::Retry {
                account: AccountId(1),
                message: MessageId(3)
            })
        );
    }

    #[gpui_kit::test]
    async fn a_failed_render_falls_back_to_the_simplified_text(cx: &mut TestAppContext) {
        let reader = cx.new(|cx| {
            let mut reader = Reader::new(cx);
            reader.show(newsletter(0), cx);
            reader.viewport = Some(VIEWPORT);
            reader
        });
        let target = Target {
            key: key(1),
            viewport: VIEWPORT,
            remote: Remote::Blocked,
        };
        reader.update(cx, |reader, cx| {
            reader.rendered(target, Err(mail_render::Error("boom".into())), cx)
        });
        cx.run_until_parked();
        let (page, markdown) =
            cx.update(|cx| (reader.read(cx).shows_page(), reader.read(cx).markdown.clone()));
        assert!(
            !page && markdown.is_some_and(|markdown| markdown.contains("This week in Rust mail clients")),
            "{page}"
        );
    }

    fn deep_html(word: &str) -> Body {
        let depth = 10_000;
        Body::Html(Arc::new(mail_mime::sanitize_html(
            &format!("{}{word}{}", "<div>".repeat(depth), "</div>".repeat(depth)),
            &[],
        )))
    }

    fn markdown(cx: &mut TestAppContext, reader: &Entity<Reader>) -> Option<String> {
        cx.update(|cx| {
            reader
                .read(cx)
                .markdown
                .as_ref()
                .map(|markdown| markdown.to_string())
        })
    }

    #[gpui_kit::test]
    async fn the_simplified_view_converts_a_deeply_nested_body_in_the_background(cx: &mut TestAppContext) {
        let reader = cx.new(Reader::new);
        reader.update(cx, |reader, cx| {
            reader.show(message(1, deep_html("hostile")), cx);
            reader.toggle_simplified(cx);
        });
        let before = markdown(cx, &reader);
        cx.run_until_parked();
        assert_eq!(
            (before, markdown(cx, &reader).as_deref()),
            (None, Some("hostile"))
        );
    }

    #[gpui_kit::test]
    async fn a_multi_megabyte_body_is_converted_in_the_background_and_cut_off(cx: &mut TestAppContext) {
        let huge = html(1, &"<p>filler text</p>".repeat(400_000), Vec::new());
        let reader = cx.new(Reader::new);
        reader.update(cx, |reader, cx| {
            reader.show(huge, cx);
            reader.toggle_simplified(cx);
        });
        let before = markdown(cx, &reader);
        cx.run_until_parked();
        let after = markdown(cx, &reader).unwrap_or_default();
        assert!(before.is_none() && after.ends_with("*Message truncated.*") && after.len() < 4 << 20);
    }

    #[gpui_kit::test]
    async fn switching_messages_mid_conversion_converts_the_new_one(cx: &mut TestAppContext) {
        let reader = cx.new(Reader::new);
        reader.update(cx, |reader, cx| {
            reader.show(message(1, deep_html("first")), cx);
            reader.toggle_simplified(cx);
            reader.show(message(2, deep_html("second")), cx);
        });
        cx.run_until_parked();
        assert_eq!(markdown(cx, &reader).as_deref(), Some("second"));
    }

    #[gpui_kit::test]
    async fn another_message_under_the_same_uid_mid_conversion_converts_the_new_one(cx: &mut TestAppContext) {
        let reader = cx.new(Reader::new);
        reader.update(cx, |reader, cx| {
            reader.show(renumbered(1, 10, "First", deep_html("first")), cx);
            reader.toggle_simplified(cx);
            reader.show(renumbered(1, 11, "Second", deep_html("second")), cx);
        });
        cx.run_until_parked();
        assert_eq!(markdown(cx, &reader).as_deref(), Some("second"));
    }

    #[gpui_kit::test]
    async fn the_next_message_renders_without_waiting_for_the_last(cx: &mut TestAppContext) {
        let reader = cx.new(Reader::new);
        reader.update(cx, |reader, cx| {
            reader.show(newsletter(0), cx);
            reader.set_viewport(VIEWPORT, cx);
            reader.show(newsletter(1), cx);
        });
        let rendering = cx.update(|cx| reader.read(cx).render_in_flight.map(|target| target.key));
        cx.run_until_parked();
        assert_eq!(
            (rendering, shown(cx, &reader).map(|target| target.key)),
            (Some(key(2)), Some(key(2)))
        );
    }

    #[gpui_kit::test]
    async fn the_same_uid_in_another_mailbox_is_another_message(cx: &mut TestAppContext) {
        let reader = cx.new(Reader::new);
        let mut archived = message(1, Body::Fetching);
        archived.key.mailbox = MailboxId(2);
        reader.update(cx, |reader, cx| {
            reader.show(message(1, Body::Text("Hello".into())), cx);
            reader.show(archived, cx);
        });
        assert!(cx.update(|cx| reader.read(cx).waits_for_body()));
    }

    struct Pane(Entity<Reader>);

    impl Render for Pane {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            v_flex().size_full().child(self.0.clone())
        }
    }

    #[gpui_kit::test]
    async fn a_message_under_the_uid_of_the_last_one_opens_at_the_top(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let long = |stored: u64, mailbox: u64| OpenMessage {
            message: MessageId(stored),
            key: MailKey {
                mailbox: MailboxId(mailbox),
                ..key(12)
            },
            ..message(12, Body::Text("A line of the message\n".repeat(400).into()))
        };
        let reader = cx.new(|cx| {
            let mut reader = Reader::new(cx);
            reader.show(long(1, 1), cx);
            reader
        });
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                Default::default(),
                theme::window_size(),
            ))),
            ..Default::default()
        };
        let shown = reader.clone();
        let opening = cx.update(|cx| gpui_kit::open_window(options, cx, |_, cx| cx.new(|_| Pane(shown))));
        let (window, _) = opening.await.expect("open the reader window");
        let settle = |cx: &mut TestAppContext| {
            for _ in 0..3 {
                cx.run_until_parked();
                cx.update_window(window, |_, window, cx| window.render_frame(cx))
                    .unwrap();
            }
        };
        let top = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, _| {
                window.find(("text-piece", 0usize)).bounds().origin.y
            })
            .unwrap()
        };
        settle(cx);
        let unscrolled = top(cx);
        cx.update_window(window, |_, window, cx| {
            let text = window.find(("plain-text", 1u64)).bounds();
            let scroll = ScrollEvent {
                position: text.center(),
                delta: ScrollDelta::Lines(point(0., -15.)),
                ..Default::default()
            };
            window.dispatch_event(scroll.to_platform_input(), cx);
        })
        .unwrap();
        settle(cx);
        let scrolled = top(cx);
        reader.update(cx, |reader, cx| reader.show(long(2, 2), cx));
        settle(cx);
        assert_eq!((scrolled < unscrolled, top(cx)), (true, unscrolled));
    }

    #[gpui_kit::test]
    async fn a_long_plain_text_body_lays_out_only_the_lines_on_screen(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let log = "cron: backup finished in 4 s\n".repeat(50_000);
        let reader = cx.new(|cx| {
            let mut reader = Reader::new(cx);
            reader.show(message(9, Body::Text(log.into())), cx);
            reader
        });
        let pieces = cx.update(|cx| reader.read(cx).plain_text.as_ref().unwrap().pieces.len());
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                Default::default(),
                theme::window_size(),
            ))),
            ..Default::default()
        };
        let opening = cx.update(|cx| gpui_kit::open_window(options, cx, |_, cx| cx.new(|_| Pane(reader))));
        let (window, _) = opening.await.expect("open the reader window");
        cx.run_until_parked();
        let laid_out = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                (
                    window.try_find(("text-piece", 0usize)).is_some(),
                    window.try_find(("text-piece", pieces - 1)).is_some(),
                )
            })
            .unwrap();
        assert_eq!((pieces > 100, laid_out), (true, (true, false)));
    }

    #[test]
    fn plain_text_is_cut_into_pieces_of_whole_lines_and_a_long_line_where_a_piece_fills_up() {
        let text = format!("short\n{}\nend", "€".repeat(2000));
        let pieces: Vec<_> = pieces(&text).into_iter().map(|piece| &text[piece]).collect();
        assert_eq!(
            pieces,
            [
                "short".to_owned(),
                "€".repeat(PIECE / 3),
                format!("{}\nend", "€".repeat(2000 - PIECE / 3))
            ]
        );
    }

    #[gpui_kit::test]
    async fn the_next_and_previous_message_of_the_thread_are_asked_for_and_none_past_its_ends(
        cx: &mut TestAppContext,
    ) {
        let mut shown = message(2, Body::Text("Hello".into()));
        shown.thread = vec![entry(1, true), entry(2, false), entry(3, true)];
        let reader = cx.new(|cx| {
            let mut reader = Reader::new(cx);
            reader.show(shown, cx);
            reader
        });
        let opened = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let opened = opened.clone();
            cx.subscribe(&reader, move |_, event: &ReaderEvent, _| {
                opened.borrow_mut().push(*event)
            })
            .detach();
        });
        reader.update(cx, |reader, cx| {
            reader.open_in_thread(true, cx);
            reader.open_in_thread(false, cx);
        });
        let mut oldest = message(1, Body::Text("Hi".into()));
        oldest.thread = vec![entry(1, false), entry(2, false)];
        reader.update(cx, |reader, cx| {
            reader.show(oldest, cx);
            reader.open_in_thread(false, cx);
        });
        assert_eq!(
            opened.take(),
            [ReaderEvent::Open(MessageId(3)), ReaderEvent::Open(MessageId(1))]
        );
    }

    #[gpui_kit::test]
    async fn a_page_with_remote_content_is_not_shown_once_it_is_blocked(cx: &mut TestAppContext) {
        let reader = cx.new(|cx| {
            let mut reader = Reader::new(cx);
            reader.show(newsletter(0), cx);
            reader.viewport = Some(VIEWPORT);
            reader
        });
        let target = Target {
            key: key(1),
            viewport: VIEWPORT,
            remote: Remote::Allowed,
        };
        let page = Page {
            target,
            width: VIEWPORT.width,
            height: 1.,
            bands: Vec::new(),
            truncated: false,
            links: Vec::new(),
            failed_remote: FailedRemote::default(),
        };
        reader.update(cx, |reader, cx| reader.rendered(target, Ok(Some(page)), cx));
        assert_eq!(shown(cx, &reader), None);
    }

    fn reader_with_remote_image(cx: &mut TestAppContext) -> (Entity<Reader>, Arc<AtomicUsize>) {
        let (url, requests) = missing_image_server();
        let message = html(1, r#"<img src="remote:0" width="40" height="40">"#, vec![url]);
        let reader = cx.new(Reader::new);
        reader.update(cx, |reader, cx| {
            reader.show(message, cx);
            reader.set_viewport(VIEWPORT, cx);
        });
        cx.run_until_parked();
        (reader, requests)
    }

    #[gpui_kit::test]
    async fn loading_remote_content_renders_the_page_again_with_it(cx: &mut TestAppContext) {
        let (reader, requests) = reader_with_remote_image(cx);
        let blocked = (
            shown(cx, &reader).map(|target| target.remote),
            requests.load(Ordering::SeqCst),
        );
        reader.update(cx, |reader, cx| reader.toggle_remote_content(cx));
        cx.run_until_parked();
        let allowed = (
            shown(cx, &reader).map(|target| target.remote),
            requests.load(Ordering::SeqCst),
        );
        assert_eq!(
            (blocked, allowed),
            ((Some(Remote::Blocked), 0), (Some(Remote::Allowed), 1))
        );
    }

    #[gpui_kit::test]
    async fn remote_content_stays_blocked_while_the_bar_is_hidden(cx: &mut TestAppContext) {
        let (reader, requests) = reader_with_remote_image(cx);
        reader.update(cx, |reader, cx| reader.toggle_simplified(cx));
        reader.update(cx, |reader, cx| reader.toggle_remote_content(cx));
        reader.update(cx, |reader, cx| reader.toggle_simplified(cx));
        cx.run_until_parked();
        assert_eq!(
            (
                cx.update(|cx| reader.read(cx).remote()),
                requests.load(Ordering::SeqCst)
            ),
            (Remote::Blocked, 0)
        );
    }

    #[gpui_kit::test]
    async fn a_message_without_remote_content_ignores_the_toggle(cx: &mut TestAppContext) {
        let reader = cx.new(Reader::new);
        reader.update(cx, |reader, cx| {
            reader.show(html(1, "<p>Hello</p>", Vec::new()), cx);
            reader.toggle_remote_content(cx);
        });
        assert_eq!(cx.update(|cx| reader.read(cx).remote()), Remote::Blocked);
    }

    #[gpui_kit::test]
    async fn the_bar_says_loading_until_the_remote_page_is_rendered(cx: &mut TestAppContext) {
        let (reader, _) = reader_with_remote_image(cx);
        reader.update(cx, |reader, cx| reader.toggle_remote_content(cx));
        let loading = cx.update(|cx| matches!(reader.read(cx).remote_content_state(), RemoteState::Loading));
        cx.run_until_parked();
        let done = cx.update(|cx| matches!(reader.read(cx).remote_content_state(), RemoteState::Loading));
        assert_eq!((loading, done), (true, false));
    }

    #[gpui_kit::test]
    async fn the_bar_counts_remote_items_that_failed_and_retry_fetches_them_again(cx: &mut TestAppContext) {
        let (reader, requests) = reader_with_remote_image(cx);
        reader.update(cx, |reader, cx| reader.toggle_remote_content(cx));
        cx.run_until_parked();
        let failed = cx.update(|cx| matches!(reader.read(cx).remote_content_state(), RemoteState::Failed(failed) if failed.refused == 1));
        let first = requests.load(Ordering::SeqCst);
        reader.update(cx, |reader, cx| reader.retry_remote_content(cx));
        let page_kept = cx.update(|cx| reader.read(cx).page.is_some());
        let retrying = cx.update(|cx| matches!(reader.read(cx).remote_content_state(), RemoteState::Loading));
        cx.run_until_parked();
        assert_eq!(
            (
                failed,
                page_kept,
                retrying,
                first,
                requests.load(Ordering::SeqCst)
            ),
            (true, true, true, 1, 2)
        );
    }

    #[gpui_kit::test]
    async fn a_failed_render_has_no_bar_so_the_toggle_is_ignored(cx: &mut TestAppContext) {
        let (reader, _) = reader_with_remote_image(cx);
        reader.update(cx, |reader, cx| {
            reader.failure = Some(mail_render::Error("boom".to_owned()));
            reader.toggle_remote_content(cx);
        });
        assert_eq!(cx.update(|cx| reader.read(cx).remote()), Remote::Blocked);
    }

    #[gpui_kit::test]
    async fn remote_content_is_blocked_again_for_the_next_message(cx: &mut TestAppContext) {
        let (reader, _) = reader_with_remote_image(cx);
        reader.update(cx, |reader, cx| reader.toggle_remote_content(cx));
        reader.update(cx, |reader, cx| reader.show(newsletter(1), cx));
        assert_eq!(cx.update(|cx| reader.read(cx).remote()), Remote::Blocked);
    }

    #[gpui_kit::test]
    async fn resizing_lays_the_page_out_again_without_fetching_again(cx: &mut TestAppContext) {
        let (reader, requests) = reader_with_remote_image(cx);
        reader.update(cx, |reader, cx| reader.toggle_remote_content(cx));
        cx.run_until_parked();
        reader.update(cx, |reader, cx| {
            reader.set_viewport(
                Viewport {
                    width: 400.,
                    scale: 1.,
                },
                cx,
            )
        });
        cx.run_until_parked();
        assert_eq!(
            (
                shown(cx, &reader).map(|target| target.viewport.width),
                requests.load(Ordering::SeqCst)
            ),
            (Some(400.), 1)
        );
    }

    #[gpui_kit::test]
    async fn showing_another_message_cancels_the_renders_of_the_last(cx: &mut TestAppContext) {
        let reader = cx.new(Reader::new);
        let first_session = reader.update(cx, |reader, cx| {
            reader.show(newsletter(0), cx);
            reader.session.clone()
        });
        reader.update(cx, |reader, cx| {
            reader.show(newsletter(1), cx);
            reader.set_viewport(VIEWPORT, cx);
        });
        cx.run_until_parked();
        let html = SanitizedHtml {
            html: "<p>Hello</p>".to_owned(),
            remote_resources: Vec::new(),
        };
        let first_renders = mail_render::render(&html, 100., 1., Remote::Blocked, &first_session);
        assert_eq!(
            (
                matches!(first_renders, Ok(None)),
                shown(cx, &reader).map(|target| target.key)
            ),
            (true, Some(key(2)))
        );
    }

    #[test]
    fn the_bar_says_why_remote_content_did_not_load() {
        let failed = |unreachable, refused, over_limit| {
            failed_text(FailedRemote {
                unreachable,
                refused,
                over_limit,
            })
        };
        assert_eq!(
            [failed(1, 0, 0), failed(0, 2, 0), failed(0, 0, 3), failed(1, 2, 0)],
            [
                "1 remote item could not be reached. Check your connection, then retry.",
                "The server refused 2 remote items.",
                "3 remote items were over this message's limits and were not loaded.",
                "3 remote items did not load: 1 unreachable, 2 refused."
            ]
        );
    }
}
