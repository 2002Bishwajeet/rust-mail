//! The product theme over GPUI Kit's (docs/DESIGN.md, "Type, colour, spacing"): cool neutrals and
//! one blue-violet accent in light and dark, the type scale, and the window geometry. Colour and
//! pixel literals live in this module and nowhere else in the app; a test enforces it (#18).
//! Spacing and radius come from GPUI Kit's tokens: `cx.theme().spacing_tokens()`, `cx.theme().radius`.

#[cfg(test)]
mod literals;

use std::rc::Rc;

use gpui_kit::component::{Theme, ThemeConfig, ThemeRegistry};
use gpui_kit::{App, Context, Pixels, Rems, Size, Styled, Subscription, Window, px, rems, size};

const THEMES: &str = include_str!("rust-mail.json");
const LIGHT: &str = "rust-mail Light";
const DARK: &str = "rust-mail Dark";

/// Installs the product palette as GPUI Kit's light and dark themes and applies the current mode.
/// Call once after `gpui_kit::init`.
pub fn init(cx: &mut App) {
    let Some((light, dark)) = product_themes(ThemeRegistry::global_mut(cx)) else {
        return;
    };
    let theme = Theme::global_mut(cx);
    theme.light_theme = light;
    theme.dark_theme = dark;
    let mode = theme.mode;
    Theme::change(mode, None, cx);
}

fn product_themes(registry: &mut ThemeRegistry) -> Option<(Rc<ThemeConfig>, Rc<ThemeConfig>)> {
    registry.load_themes_from_str(THEMES).ok()?;
    let themes = registry.themes();
    Some((themes.get(LIGHT)?.clone(), themes.get(DARK)?.clone()))
}

/// Switches between the light and dark theme whenever the OS appearance changes.
pub fn follow_system_appearance<T: 'static>(window: &mut Window, cx: &mut Context<T>) -> Subscription {
    cx.observe_window_appearance(window, |_, window, cx| {
        Theme::sync_system_appearance(Some(window), cx);
    })
}

/// The size a new main window opens at.
pub fn window_size() -> Size<Pixels> {
    size(px(1280.), px(800.))
}

/// The width of the message list column beside the reader.
pub fn message_list_width() -> Rems {
    rems(24.)
}

/// Below this window width the sidebar shrinks to its icons, leaving the reader room.
pub fn compact_sidebar_below() -> Rems {
    rems(70.)
}

/// The width of the account setup form.
pub fn setup_form_width() -> Rems {
    rems(28.)
}

/// The width of the sender column in a compact message row.
pub fn sender_column_width() -> Rems {
    rems(8.)
}

/// The narrowest a message row's snippet draws. With less room beside the subject it wraps onto a
/// hidden second line rather than drawing a lone ellipsis.
pub fn snippet_min_width() -> Rems {
    rems(6.)
}

/// The height of the gallery's mailbox frame. The sidebar lists its rows virtually, so it needs
/// a definite height to draw them.
pub fn gallery_mailboxes_height() -> Rems {
    rems(10.)
}

/// The narrowest the reader header or the remote content bar's text draws before the button
/// beside it wraps underneath.
pub fn reader_wrap_width() -> Rems {
    rems(10.)
}

/// The widest the reader's simplified text runs, to keep lines readable.
pub fn reader_text_width() -> Rems {
    rems(42.)
}

/// The tallest the reader's list of a thread's messages grows, about five compact rows, before it
/// scrolls and leaves the rest to the message.
pub fn thread_list_height() -> Rems {
    rems(12.)
}

/// How far above and below the lines on screen the reader lays out a plain-text body, so a
/// scroll doesn't uncover lines still to be laid out.
pub fn plain_text_overdraw() -> Pixels {
    px(600.)
}

/// The diameter of the unread dot in a message row.
pub fn unread_dot_size() -> Rems {
    rems(0.5)
}

/// The narrowest the text being typed into a recipient field draws before it wraps under the
/// chips.
pub fn recipient_input_width() -> Rems {
    rems(10.)
}

/// The width of the To, Cc, Bcc and Subject labels in the compose pane.
pub fn compose_label_width() -> Rems {
    rems(4.)
}

/// The tallest the quoted message below a draft's text grows before it scrolls.
pub fn quote_height() -> Rems {
    rems(14.)
}

/// A role in the type scale. Sizes are in rems of the theme's 16 px base font, so they follow
/// interface zoom with the rest of GPUI Kit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextRole {
    /// Dates, counts and other metadata: 12 px.
    Meta,
    /// App-owned chrome such as section labels, trust lines and notices: 13 px. GPUI Kit's own
    /// controls draw their labels at 14 px.
    Chrome,
    /// Message list rows: 14 px.
    List,
    /// Message body text in the reader: 15 px with a 1.5 line height.
    Reader,
    /// The subject at the top of the reader: 18 px.
    Title,
}

impl TextRole {
    pub fn size(self) -> Rems {
        rems(self.metrics().0)
    }

    pub fn line_height(self) -> Rems {
        rems(self.metrics().1)
    }

    fn metrics(self) -> (f32, f32) {
        match self {
            Self::Meta => (0.75, 1.),
            Self::Chrome => (0.8125, 1.125),
            Self::List => (0.875, 1.25),
            Self::Reader => (0.9375, 0.9375 * 1.5),
            Self::Title => (1.125, 1.5),
        }
    }
}

/// Sets an element's text size and line height from a [`TextRole`].
pub trait StyledText: Styled + Sized {
    fn text_role(self, role: TextRole) -> Self {
        self.text_size(role.size()).line_height(role.line_height())
    }
}

impl<E: Styled> StyledText for E {}

#[cfg(test)]
mod tests {
    use gpui_kit::{Hsla, Rgba};

    use super::*;

    fn themes() -> (Theme, Theme) {
        let (light, dark) = product_themes(&mut ThemeRegistry::default()).expect("bundled themes load");
        let applied = |config: Rc<ThemeConfig>| {
            let mut theme = Theme::default();
            theme.apply_config(&config);
            theme
        };
        (applied(light), applied(dark))
    }

    fn base_font_size() -> Pixels {
        themes().0.font_size
    }

    fn pixels(length: Rems) -> f32 {
        f32::from(length * base_font_size())
    }

    fn luminance(color: Rgba) -> f32 {
        let linear = |channel: f32| {
            if channel <= 0.040_45 {
                channel / 12.92
            } else {
                ((channel + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
    }

    fn over(top: Hsla, bottom: Hsla) -> Rgba {
        let (top, bottom) = (top.to_rgb(), bottom.to_rgb());
        let mix = |a: f32, b: f32| a * top.a + b * (1. - top.a);
        Rgba {
            r: mix(top.r, bottom.r),
            g: mix(top.g, bottom.g),
            b: mix(top.b, bottom.b),
            a: 1.,
        }
    }

    /// WCAG 2.2 contrast ratio of `text` drawn on `surface`, which may be translucent over `ground`.
    fn contrast(text: Hsla, surface: Hsla, ground: Hsla) -> f32 {
        let surface = over(surface, ground);
        let text = luminance(over(text, surface.into()));
        let surface = luminance(surface);
        (text.max(surface) + 0.05) / (text.min(surface) + 0.05)
    }

    fn assert_readable(theme: &Theme) {
        let ground = theme.background;
        let pairs = [
            ("foreground", theme.foreground, theme.background, 7.),
            ("muted text", theme.muted_foreground, theme.background, 4.5),
            ("muted text on muted", theme.muted_foreground, theme.muted, 4.5),
            (
                "muted text in the sidebar",
                theme.muted_foreground,
                theme.sidebar,
                4.5,
            ),
            (
                "muted text on a selected row",
                theme.muted_foreground,
                theme.list_active,
                4.5,
            ),
            ("text on a selected row", theme.foreground, theme.list_active, 7.),
            (
                "active mailbox",
                theme.sidebar_accent_foreground,
                theme.sidebar_accent,
                7.,
            ),
            ("primary button", theme.primary_foreground, theme.primary, 4.5),
            ("error text", theme.danger, theme.background, 4.5),
            ("danger button", theme.danger_foreground, theme.danger, 4.5),
            ("focus ring", theme.ring, theme.background, 3.),
            ("unread dot", theme.primary, theme.background, 3.),
        ];
        for (name, text, surface, minimum) in pairs {
            let ratio = contrast(text, surface, ground);
            assert!(
                ratio >= minimum,
                "{} {name}: {ratio:.2} < {minimum}",
                theme.theme_name()
            );
        }
    }

    #[test]
    fn the_bundled_themes_cover_light_and_dark() {
        let (light, dark) = themes();
        assert_eq!((light.is_dark(), dark.is_dark()), (false, true));
    }

    #[test]
    fn light_theme_text_meets_wcag_aa() {
        assert_readable(&themes().0);
    }

    #[test]
    fn dark_theme_text_meets_wcag_aa() {
        assert_readable(&themes().1);
    }

    #[test]
    fn the_accent_is_blue_violet() {
        let (light, dark) = themes();
        for accent in [light.primary, dark.primary] {
            assert!((0.62..=0.75).contains(&accent.h), "hue {}", accent.h * 360.);
        }
    }

    #[test]
    fn neutrals_have_a_slight_cool_tint() {
        let (light, dark) = themes();
        for neutral in [light.border, light.muted_foreground, dark.background, dark.muted] {
            assert!((0.55..=0.7).contains(&neutral.h), "hue {}", neutral.h * 360.);
            assert!(neutral.s > 0. && neutral.s <= 0.25, "saturation {}", neutral.s);
        }
    }

    #[test]
    fn overlays_alone_cast_shadows() {
        let (light, dark) = themes();
        assert!(!light.shadow && !dark.shadow);
    }

    #[test]
    fn chrome_text_is_13_to_14_px() {
        assert!((13.0..=14.0).contains(&pixels(TextRole::Chrome.size())));
    }

    #[test]
    fn list_text_is_14_px() {
        assert_eq!(pixels(TextRole::List.size()), 14.);
    }

    #[test]
    fn reader_text_is_15_px_with_a_1_5_line_height() {
        assert_eq!(
            (
                pixels(TextRole::Reader.size()),
                pixels(TextRole::Reader.line_height())
            ),
            (15., 22.5)
        );
    }

    #[test]
    fn every_role_has_room_for_its_text() {
        for role in [
            TextRole::Meta,
            TextRole::Chrome,
            TextRole::List,
            TextRole::Reader,
            TextRole::Title,
        ] {
            assert!(role.line_height().0 > role.size().0, "{role:?}");
        }
    }
}
