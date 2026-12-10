//! The reader pane. HTML bodies are laid out by Blitz (`mail-render`) at the pane's width and
//! shown as images with a hotspot over each link, or as simplified Markdown when the user asks
//! for it or Blitz fails (ADR-0004).

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::base::Selectable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextView;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _, Render,
    RenderImage, Role, SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _, Task,
    TestSupportExt as _, Window, actions, canvas, div, img, prelude::FluentBuilder as _, px, rems,
};
use image::{Frame, RgbaImage};
use mail_mime::SanitizedHtml;
use mail_render::{Link, Remote};

use crate::messages::Message;

actions!(reader, [ToggleRemoteContent, ToggleSimplified]);

/// How an HTML body is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyView {
    /// Laid out as the sender designed it.
    Original,
    /// Text, headings, lists and links only.
    Simplified,
}

/// What a page was rendered for; a page for anything else is redone.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Target {
    uid: u64,
    width: f32,
    scale: f32,
    remote: Remote,
}

struct Page {
    target: Target,
    width: f32,
    height: f32,
    bands: Vec<Band>,
    links: Vec<Link>,
}

struct Band {
    image: Arc<RenderImage>,
    top: f32,
    height: f32,
}

/// The selected message: its header, the remote content bar and its body.
pub struct Reader {
    message: Option<Message>,
    view: BodyView,
    remote: Remote,
    /// The body's width and the window's scale factor, as last laid out.
    viewport: Option<(f32, f32)>,
    page: Option<Page>,
    /// Why Blitz couldn't show the message.
    failure: Option<String>,
    markdown: Option<SharedString>,
    /// At most one render runs; when it ends, the next one starts if the target moved on.
    rendering: bool,
    _render: Option<Task<()>>,
}

impl Reader {
    pub fn new() -> Self {
        Self {
            message: None,
            view: BodyView::Original,
            remote: Remote::Blocked,
            viewport: None,
            page: None,
            failure: None,
            markdown: None,
            rendering: false,
            _render: None,
        }
    }

    /// Shows `message`, with its remote content blocked.
    pub fn show(&mut self, message: Option<Message>, cx: &mut Context<Self>) {
        if message.as_ref().map(|m| m.uid) == self.uid() {
            return;
        }
        self.message = message;
        self.remote = Remote::Blocked;
        self.failure = None;
        self.markdown = None;
        self.drop_page(cx);
        self.update_body(cx);
    }

    pub fn toggle_remote_content(&mut self, cx: &mut Context<Self>) {
        self.remote = match self.remote {
            Remote::Blocked => Remote::Allowed,
            Remote::Allowed => Remote::Blocked,
        };
        self.update_body(cx);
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

    fn uid(&self) -> Option<u64> {
        self.message.as_ref().map(|message| message.uid)
    }

    fn html(&self) -> Option<Arc<SanitizedHtml>> {
        self.message.as_ref()?.html.clone()
    }

    fn set_viewport(&mut self, viewport: (f32, f32), cx: &mut Context<Self>) {
        if self.viewport != Some(viewport) {
            self.viewport = Some(viewport);
            self.update_body(cx);
        }
    }

    /// Starts what the body needs now: its Markdown, or a page for the current target.
    fn update_body(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let Some(html) = self.html() else {
            return;
        };
        if self.view == BodyView::Simplified || self.failure.is_some() {
            if self.markdown.is_none() {
                self.markdown = Some(mail_render::to_markdown(&html.html).into());
            }
            return;
        }
        let (Some(uid), Some((width, scale))) = (self.uid(), self.viewport) else {
            return;
        };
        let target = Target {
            uid,
            width,
            scale,
            remote: self.remote,
        };
        if self.rendering || self.page.as_ref().is_some_and(|page| page.target == target) {
            return;
        }
        self.rendering = true;
        let render = cx
            .background_executor()
            .spawn(async move { render_page(&html, target) });
        self._render = Some(cx.spawn(async move |this, cx| {
            let page = render.await;
            this.update(cx, |this, cx| this.rendered(target, page, cx)).ok();
        }));
    }

    fn rendered(&mut self, target: Target, page: Result<Page, mail_render::Error>, cx: &mut Context<Self>) {
        self.rendering = false;
        if self.uid() == Some(target.uid) {
            match page {
                Ok(page) => {
                    self.drop_page(cx);
                    self.page = Some(page);
                }
                Err(error) => self.failure = Some(error.to_string()),
            }
        }
        self.update_body(cx);
    }

    /// GPUI keeps an image in its atlas until told to drop it.
    fn drop_page(&mut self, cx: &mut App) {
        for band in self.page.take().into_iter().flat_map(|page| page.bands) {
            cx.drop_image(band.image, None);
        }
    }

    fn render_header(&self, message: &Message, cx: &Context<Self>) -> impl IntoElement {
        let simplified = self.view == BodyView::Simplified;
        v_flex()
            .px_6()
            .pt_6()
            .pb_3()
            .gap_1()
            .child(div().text_xl().font_semibold().child(message.subject.clone()))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(div().min_w_0().truncate().child(message.sender.clone()))
                    .child("·")
                    .child(message.date_label())
                    .child(div().flex_1())
                    .when(message.html.is_some(), |row| {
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
                                    Some(crate::inbox::KEY_CONTEXT),
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_simplified(cx))),
                        )
                    }),
            )
    }

    fn render_remote_bar(&self, html: &SanitizedHtml, cx: &Context<Self>) -> Option<impl IntoElement> {
        if html.remote_resources.is_empty() || self.view == BodyView::Simplified || self.failure.is_some() {
            return None;
        }
        let (text, action) = match self.remote {
            Remote::Blocked => ("Remote images and styles are blocked.", "Load remote content"),
            Remote::Allowed => ("Remote images and styles are loaded.", "Block remote content"),
        };
        Some(
            h_flex()
                .flex_wrap()
                .mx_6()
                .mb_3()
                .pl_3()
                .pr_1()
                .py_1()
                .gap_2()
                .rounded(cx.theme().radius)
                .bg(cx.theme().muted)
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(Icon::new(IconName::ImageOff).small())
                .child(div().flex_1().min_w(rems(10.)).child(text))
                .child(
                    Button::new("toggle-remote-content")
                        .ghost()
                        .small()
                        .label(action)
                        .tooltip_with_action(action, &ToggleRemoteContent, Some(crate::inbox::KEY_CONTEXT))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_remote_content(cx))),
                ),
        )
    }

    fn render_body(&self, message: &Message, cx: &Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        if message.html.is_none() {
            return div()
                .text_color(muted)
                .child("This sample message has no body.")
                .into_any_element();
        }
        if let (BodyView::Simplified, _) | (_, Some(_)) = (self.view, &self.failure) {
            let markdown = self.markdown.clone().unwrap_or_default();
            return v_flex()
                .w_full()
                .max_w(rems(42.))
                .gap_3()
                .when(self.failure.is_some(), |body| {
                    body.child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child("The original layout couldn't be shown, so this is the simplified text."),
                    )
                })
                .child(
                    div()
                        .id(("simplified-text", message.uid))
                        .child(TextView::markdown(("markdown", message.uid), markdown).selectable(true))
                        .test_support(),
                )
                .into_any_element();
        }
        match &self.page {
            Some(page) => render_page_element(page, cx).into_any_element(),
            None => div().into_any_element(),
        }
    }
}

impl Default for Reader {
    fn default() -> Self {
        Self::new()
    }
}

impl Render for Reader {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(message) = self.message.clone() else {
            return v_flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .justify_center()
                .text_color(cx.theme().muted_foreground)
                .child("No message selected.");
        };
        let reader = cx.entity().downgrade();
        let viewport = self.viewport;
        let width_probe = canvas(
            move |bounds, window, cx| {
                let measured = (f32::from(bounds.size.width).floor(), window.scale_factor());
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
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(self.render_header(&message, cx))
            .children(
                message
                    .html
                    .as_deref()
                    .and_then(|html| self.render_remote_bar(html, cx)),
            )
            .child(
                div()
                    .px_6()
                    .pb_6()
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .child(width_probe)
                            .child(self.render_body(&message, cx)),
                    )
                    .overflow_y_scrollbar()
                    .id(("message-body", message.uid))
                    .flex_1()
                    .min_h_0(),
            )
    }
}

/// The page's bands stacked top to bottom, with a hotspot over each line of each link.
fn render_page_element(page: &Page, cx: &App) -> impl IntoElement {
    let hotspots = page
        .links
        .iter()
        .flat_map(|link| link.rects.iter().map(move |rect| (link, rect)))
        .enumerate()
        .map(|(index, (link, rect))| {
            let href = link.href.clone();
            let tooltip = SharedString::from(link.href.clone());
            let label = if link.text.is_empty() {
                link.href.clone()
            } else {
                link.text.clone()
            };
            div()
                .id(("link", index))
                .absolute()
                .left(px(rect.x))
                .top(px(rect.y))
                .w(px(rect.width))
                .h(px(rect.height))
                .cursor_pointer()
                .role(Role::Link)
                .aria_label(label)
                .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                .on_click(move |_, _, cx| cx.open_url(&href))
                .test_support()
        });
    div()
        .relative()
        .w(px(page.width))
        .h(px(page.height))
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
        .children(hotspots)
}

/// Runs on a background thread: Blitz is CPU-bound and may wait on the network.
fn render_page(html: &SanitizedHtml, target: Target) -> Result<Page, mail_render::Error> {
    let page = mail_render::render(html, target.width, target.scale, target.remote)?;
    let mut top = 0.;
    let bands = page
        .bands
        .into_iter()
        .map(|band| {
            let height = band.height as f32 / target.scale;
            let image = render_image(band)?;
            let band = Band { image, top, height };
            top += height;
            Some(band)
        })
        .collect::<Option<_>>()
        .ok_or_else(|| mail_render::Error("a band's pixels don't match its size".into()))?;
    Ok(Page {
        target,
        width: page.width,
        height: page.height,
        bands,
        links: page.links,
    })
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
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::*;
    use crate::messages::newsletters;

    #[gpui_kit::test]
    async fn a_failed_render_falls_back_to_the_simplified_text(cx: &mut TestAppContext) {
        let reader = cx.new(|cx| {
            let mut reader = Reader::new();
            reader.show(newsletters(1).into_iter().next(), cx);
            reader
        });
        let target = Target {
            uid: 1,
            width: 600.,
            scale: 1.,
            remote: Remote::Blocked,
        };
        reader.update(cx, |reader, cx| {
            reader.rendered(target, Err(mail_render::Error("boom".into())), cx)
        });
        let (page, markdown) =
            cx.update(|cx| (reader.read(cx).shows_page(), reader.read(cx).markdown.clone()));
        assert!(
            !page && markdown.is_some_and(|markdown| markdown.contains("This week in Rust mail clients")),
            "{page}"
        );
    }
}
