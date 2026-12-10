//! The rust-mail desktop app, built on GPUI Kit (ADR-0001).

mod assets;
pub mod components;
mod dates;
pub mod demo;
#[cfg(feature = "driver")]
pub mod driver;
#[cfg(any(debug_assertions, feature = "driver"))]
pub mod gallery;
mod inbox;
pub mod mail;
mod palette;
pub mod profile;
mod reader;
pub mod setup;
pub mod theme;
mod thread_list;

use gpui_kit::App;

pub use assets::AppAssets;
pub use inbox::{AddAccount, Archive, Delete, FocusSearch, Inbox, OpenPalette, ToggleFlag, ToggleRead};
pub use mail::{Mail, MailEvent};
pub use mail_render::Remote;
pub use profile::Profile;
pub use reader::{
    Body, BodyView, MessageKey, OpenMessage, Reader, ReaderEvent, ThreadEntry, ToggleRemoteContent,
    ToggleSimplified,
};

/// Installs the product theme and binds the app's keys. Call once after `gpui_kit::init`.
pub fn init(cx: &mut App) {
    theme::init(cx);
    inbox::init(cx);
    #[cfg(any(debug_assertions, feature = "driver"))]
    gallery::init(cx);
}
