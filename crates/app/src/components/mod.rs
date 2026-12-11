//! The mail components every screen composes, drawn from the product theme (#18).
//! `gallery` shows each of them in each state.

mod body_notice;
mod empty_state;
mod mailbox_row;
mod message_row;
mod reader_header;
mod toolbar_button;
mod undo_toast;

pub use body_notice::BodyNotice;
pub use empty_state::EmptyState;
pub use mailbox_row::MailboxRow;
pub use message_row::{Density, MessageRow};
pub use reader_header::{ReaderHeader, Signature, Trust};
pub use toolbar_button::ToolbarButton;
pub use undo_toast::undo_toast;
