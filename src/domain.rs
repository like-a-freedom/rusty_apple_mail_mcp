//! Domain types for email messages and attachments.

mod attachment;
mod mailbox_url;
mod message;

pub use attachment::{AttachmentContent, AttachmentMeta, ContentFormat};
pub(crate) use mailbox_url::{MailboxSegment, MailboxUrl, percent_decode_lossy};
pub use message::{MessageFull, MessageMeta, extract_mailbox_name, timestamp_to_iso};
