//! The rust-mail desktop app, built on GPUI Kit (ADR-0001).

mod assets;
pub mod components;
#[cfg(feature = "driver")]
pub mod driver;
#[cfg(any(debug_assertions, feature = "driver"))]
pub mod gallery;
mod inbox;
mod messages;
mod reader;
pub mod theme;

use gpui_kit::App;

pub use assets::AppAssets;
pub use inbox::Inbox;
pub use mail_render::Remote;
pub use reader::{BodyView, Reader, ToggleRemoteContent, ToggleSimplified};

/// Installs the product theme and binds the app's keys. Call once after `gpui_kit::init`.
pub fn init(cx: &mut App) {
    theme::init(cx);
    inbox::init(cx);
    #[cfg(any(debug_assertions, feature = "driver"))]
    gallery::init(cx);
}
