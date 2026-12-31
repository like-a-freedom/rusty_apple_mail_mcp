//! Filesystem implementation of `AttachmentStore`.

use super::message_lookup::{load_accessible_message, locate_message_file};
use super::parser::{Payloads, read_revision};
use super::revision::payload_revision;
use super::{CacheRegistry, EmlxLocator, RawAttachment, extract_text};
use crate::config::MailConfigBuilder;
use crate::db::{MailRepository, SqliteMailRepository};
use crate::error::MailMcpError;
use crate::{AttachmentContent, AttachmentMeta, MailConfig};
use std::path::{Path, PathBuf};

/// Filesystem-backed attachment store.
///
/// Uses the existing mail locator and parser to find and extract attachments.
/// The root overrides the mail directory. Version and scope use the startup configuration.
#[derive(Debug)]
pub struct FilesystemAttachmentStore {
    mail_root: PathBuf,
}

impl FilesystemAttachmentStore {
    /// Create a new attachment store for the given mail root.
    pub fn new(mail_root: impl Into<PathBuf>) -> Self {
        Self {
            mail_root: mail_root.into(),
        }
    }

    /// Get the mail root directory.
    pub fn mail_root(&self) -> &Path {
        &self.mail_root
    }
}

impl crate::mail::AttachmentStore for FilesystemAttachmentStore {
    fn get_attachment(
        &self,
        message_id: i64,
        attachment_index: usize,
    ) -> Result<AttachmentContent, MailMcpError> {
        let config = MailConfigBuilder::new()
            .mail_directory(self.mail_root.to_owned())
            .load_account_metadata()
            .build()?;
        let repo = SqliteMailRepository::new(config.envelope_db_path())?;
        let registry = CacheRegistry::new();
        let locator = EmlxLocator::new(&registry);
        read_attachment(&config, &repo, &locator, (message_id, attachment_index))
            .map(|(item, _)| item)
    }

    fn mail_root(&self) -> &Path {
        &self.mail_root
    }
}

/// Load the authorized attachment once for both the library and paginated clients.
pub(crate) fn read_attachment(
    config: &MailConfig,
    repo: &dyn MailRepository,
    locator: &EmlxLocator<'_>,
    (message_id, index): (i64, usize),
) -> Result<(AttachmentContent, String), MailMcpError> {
    let row = load_accessible_message(config, repo, message_id)?.ok_or_else(|| {
        MailMcpError::MessageNotFound {
            id: message_id.to_string(),
        }
    })?;
    let path = locate_message_file(locator, config, &row)?.ok_or_else(|| {
        MailMcpError::Validation(
            "Message body file not found on disk (emlx missing). Check Mail sync status.".into(),
        )
    })?;
    let (parsed, source) =
        read_revision(&path, Payloads::Only(index)).map_err(classify_parse_error)?;
    let id = format!("{message_id}:{index}");
    let raw =
        parsed
            .attachments
            .into_iter()
            .next()
            .ok_or_else(|| MailMcpError::AttachmentNotFound {
                id: id.to_owned(),
                message_id: message_id.to_string(),
            })?;
    extract_attachment(id, raw, &source)
}

fn classify_parse_error(error: MailMcpError) -> MailMcpError {
    match error {
        MailMcpError::BodyFileNotFound { .. } => MailMcpError::Validation(
            "Failed to parse message body file. Check Mail sync status and retry.".into(),
        ),
        other => other,
    }
}

fn extract_attachment(
    id: String,
    raw: RawAttachment,
    source: &str,
) -> Result<(AttachmentContent, String), MailMcpError> {
    let Some(bytes) = raw.content else {
        return Err(MailMcpError::Validation(
            "Attachment content is unavailable in the parsed message. \
             Check the original file in Apple Mail."
                .into(),
        ));
    };
    let meta = AttachmentMeta {
        id,
        filename: raw.filename.unwrap_or_else(|| "unnamed".into()),
        mime_type: raw.mime_type,
        size_bytes: raw.size_bytes,
    };
    let revision = payload_revision(&bytes, source, &meta.id, &meta.mime_type);
    let result = match extract_text(&bytes, &meta.mime_type) {
        Ok(text) => AttachmentContent::extracted(meta, text, "extracted"),
        Err(error) => AttachmentContent::not_available(meta, error.to_string()),
    };
    Ok((result, revision))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn permission_errors_remain_infrastructure_failures() {
        let error = MailMcpError::Io(std::io::ErrorKind::PermissionDenied.into());
        std::assert_matches!(classify_parse_error(error), MailMcpError::Io(_));
    }

    #[test]
    fn filesystem_store_creation() {
        let temp_dir = TempDir::new().unwrap();
        let store = FilesystemAttachmentStore::new(temp_dir.path());
        assert_eq!(store.mail_root(), temp_dir.path());
    }
}
