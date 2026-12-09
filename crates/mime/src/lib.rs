//! RFC 5322 / MIME: parsing received mail into what the reader, search and MCP need,
//! sanitising its HTML, and building outgoing messages.

mod build;
mod parse;
mod sanitize;

pub use build::{Draft, NewAttachment, build_message};
pub use parse::{Attachment, ParsedMessage, Pgp, parse};
pub use sanitize::{SanitizedHtml, html_to_text, sanitize_html};
