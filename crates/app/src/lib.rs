//! The rust-mail desktop app, built on GPUI Kit (ADR-0001).

mod assets;
#[cfg(feature = "driver")]
pub mod driver;
mod inbox;
mod messages;

pub use assets::AppAssets;
pub use inbox::{Inbox, init};
