//! The rust-mail desktop app, built on GPUI Kit (ADR-0001).

mod assets;
#[cfg(feature = "driver")]
pub mod driver;
mod inbox;
mod messages;
mod reader;

pub use assets::AppAssets;
pub use inbox::{Inbox, init};
pub use mail_render::Remote;
pub use reader::{BodyView, Reader, ToggleRemoteContent, ToggleSimplified};
