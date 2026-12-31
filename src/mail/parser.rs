//! Parse .emlx files to extract email content and attachments.
//!
//! The .emlx format consists of:
//! 1. A byte count on the first line
//! 2. The RFC 2822 email bytes
//! 3. Optional XML metadata (plist)
//!
//! We use the `mail-parser` crate to parse the RFC 2822 content.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use mail_parser::MessageParser;
use walkdir::WalkDir;

use super::scoped_file::{ScopedFile, check_local_file_tree};
use crate::domain::AttachmentMeta;
use crate::error::MailMcpError;

/// A parsed email with body and attachment data.
#[derive(Debug, Clone)]
pub struct ParsedEmail {
    /// Plain text body (if available)
    pub body_text: Option<String>,
    /// HTML body (if available)
    pub body_html: Option<String>,
    /// Attachments found in the email
    pub attachments: Vec<RawAttachment>,
}

/// Raw attachment data extracted from an email.
#[derive(Debug, Clone)]
pub struct RawAttachment {
    /// Filename of the attachment (if available)
    pub filename: Option<String>,
    /// MIME type of the attachment
    pub mime_type: String,
    /// Size of the attachment content in bytes
    pub size_bytes: u64,
    /// Raw bytes of the attachment
    pub content: Option<Vec<u8>>,
    /// Whether the attachment is inline (embedded in the message body)
    pub is_inline: bool,
}

/// Parse an .emlx file and extract its content.
///
/// # Arguments
///
/// * `path` - Path to the .emlx file
///
/// # Returns
///
/// Parsed email content or an error.
///
/// # Errors
///
/// Returns [`MailMcpError`] if the file cannot be read or parsed.
pub fn parse_emlx(path: &Path) -> Result<ParsedEmail, MailMcpError> {
    parse_emlx_internal(path, Payloads::All)
}

/// Parse an `.emlx` file while skipping attachment byte copies.
///
/// # Errors
///
/// Returns [`MailMcpError`] if the file cannot be read or parsed.
pub fn parse_emlx_without_attachment_content(path: &Path) -> Result<ParsedEmail, MailMcpError> {
    parse_emlx_internal(path, Payloads::Metadata)
}

/// Hard cap on .emlx file size read into memory (256 MiB).
pub(crate) const MAX_EMLX_BYTES: u64 = 256 * 1024 * 1024;

/// Hard cap on external attachment file size read into memory (256 MiB).
pub(crate) const MAX_EXTERNAL_ATTACHMENT_BYTES: u64 = 256 * 1024 * 1024;

/// Read a file into memory after enforcing a hard size cap.
///
/// Mail content is attacker-controlled; the cap keeps a multi-gigabyte
/// message file (e.g. Mail Drop) from exhausting server memory.
///
/// # Errors
///
/// Returns [`MailMcpError::BodyFileNotFound`] when the file is missing and
/// [`MailMcpError::Validation`] when the file exceeds `max_bytes`.
fn read_file_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, MailMcpError> {
    let file = fs::File::open(path).map_err(|error| classify_file_error(path, error.into()))?;
    read_bounded(file, max_bytes)?.ok_or_else(|| too_large(max_bytes))
}

fn classify_file_error(path: &Path, error: MailMcpError) -> MailMcpError {
    match error {
        MailMcpError::Io(err) if err.kind() == std::io::ErrorKind::NotFound => {
            MailMcpError::BodyFileNotFound {
                path: path.to_owned(),
            }
        }
        other => other,
    }
}

fn too_large(max_bytes: u64) -> MailMcpError {
    MailMcpError::Validation(format!(
        "File is too large to read into memory (limit {max_bytes} bytes)."
    ))
}

// None represents a size limit, including growth after the initial stat.
fn read_bounded(file: fs::File, max_bytes: u64) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let len = file.metadata()?.len();
    if len > max_bytes {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= max_bytes).then_some(bytes))
}

#[derive(Debug)]
pub(crate) struct MessageParts {
    pub body_text: Option<String>,
    pub body_html: Option<String>,
    pub attachments: Result<Vec<RawAttachment>, MailMcpError>,
}

impl MessageParts {
    fn into_email(self) -> Result<ParsedEmail, MailMcpError> {
        Ok(ParsedEmail {
            body_text: self.body_text,
            body_html: self.body_html,
            attachments: self.attachments?,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Payloads {
    Body,
    Metadata,
    Only(usize),
    All,
}

pub(crate) fn read_revision(
    located: &super::locator::LocatedMessage,
    payloads: Payloads,
) -> Result<(ParsedEmail, String), MailMcpError> {
    let (parts, revision) =
        read_parts(located, payloads)?.ok_or_else(|| too_large(MAX_EMLX_BYTES))?;
    Ok((parts.into_email()?, revision))
}

/// Return independently readable MIME parts, or None for an oversized EMLX.
pub(crate) fn read_parts(
    located: &super::locator::LocatedMessage,
    payloads: Payloads,
) -> Result<Option<(MessageParts, String)>, MailMcpError> {
    use super::revision::file_source_revision;
    let path = located.path();
    let file = located
        .file
        .open()
        .map_err(|error| classify_file_error(path, error))?;
    let metadata = file.metadata()?;
    let source = file_source_revision(&metadata, "v2")?;
    let Some(bytes) = read_bounded(file, MAX_EMLX_BYTES)? else {
        return Ok(None);
    };
    let message = emlx_content(&bytes, path)?;
    if !located
        .matches(message)
        .map_err(|_| MailMcpError::BodyFileNotFound {
            path: path.to_owned(),
        })?
    {
        return Err(MailMcpError::Validation(
            "Message identity changed during Mail sync. Restart at offset 0.".into(),
        ));
    }
    let parsed = parse_message(message, path, payloads)?;
    located
        .file
        .verify()
        .map_err(|error| classify_file_error(path, error))?;
    Ok(Some((parsed, source)))
}

fn message_bytes(file: &[u8]) -> Option<&[u8]> {
    let end = file.iter().position(|b| *b == b'\n')?;
    let count = str::from_utf8(&file[..end])
        .ok()?
        .trim()
        .parse::<usize>()
        .ok()?;
    file.get(end + 1..)?.get(..count)
}

fn emlx_content<'a>(file: &'a [u8], path: &Path) -> Result<&'a [u8], MailMcpError> {
    message_bytes(file).ok_or_else(|| MailMcpError::BodyFileNotFound {
        path: path.to_owned(),
    })
}

fn parse_emlx_internal(path: &Path, payloads: Payloads) -> Result<ParsedEmail, MailMcpError> {
    let bytes = read_file_bounded(path, MAX_EMLX_BYTES)?;
    parse_message(emlx_content(&bytes, path)?, path, payloads)?.into_email()
}

fn parse_message(
    bytes: &[u8],
    path: &Path,
    payloads: Payloads,
) -> Result<MessageParts, MailMcpError> {
    let message =
        MessageParser::default()
            .parse(bytes)
            .ok_or_else(|| MailMcpError::BodyFileNotFound {
                path: path.to_owned(),
            })?;
    // Extract body text (prefer plain text, fallback to HTML)
    let body_text = message
        .text_body()
        .find(|part| matches!(part.kind(), mail_parser::PartKind::Text))
        .and_then(|part| part.text())
        .map(|text| text.into_owned());

    let body_html = message.body_html(0).map(|s| s.to_string());

    let attachments = if matches!(payloads, Payloads::Body) {
        Ok(Vec::new())
    } else {
        read_attachments(&message, path, payloads)
    };
    Ok(MessageParts {
        body_text,
        body_html,
        attachments,
    })
}

fn read_attachments(
    message: &mail_parser::Message<'_>,
    path: &Path,
    payloads: Payloads,
) -> Result<Vec<RawAttachment>, MailMcpError> {
    let mut attachments = Vec::new();
    let names = attachment_name_counts(message);
    let mut external = None;
    for (index, attachment) in message.attachments().enumerate() {
        if matches!(payloads, Payloads::Only(requested) if requested != index) {
            continue;
        }
        let include_attachment_content = !matches!(payloads, Payloads::Metadata);
        let filename = attachment.attachment_name().map(ToString::to_string);

        // Get MIME type as string
        let mime_type = attachment.content_type().map_or_else(
            || "application/octet-stream".to_string(),
            |content_type| content_type_to_mime(&content_type),
        );

        let data = attachment.decoded();
        let name = filename
            .as_deref()
            .and_then(sanitize_attachment_filename)
            .filter(|name| data.is_empty() && names.get(*name) == Some(&1));
        let file = external_path(path, name, &mut external)?;
        let (size_bytes, content) =
            resolve_attachment_payload(file, data.as_ref(), include_attachment_content)?;

        // Check if inline based on content disposition
        let is_inline = attachment
            .content_disposition()
            .is_some_and(|d| d.is_inline());

        attachments.push(RawAttachment {
            filename,
            mime_type,
            size_bytes,
            content,
            is_inline,
        });
    }

    Ok(attachments)
}

fn attachment_name_counts(message: &mail_parser::Message<'_>) -> HashMap<String, usize> {
    let mut names = HashMap::new();
    for part in message.attachments() {
        if let Some(name) = part
            .attachment_name()
            .and_then(sanitize_attachment_filename)
        {
            *names.entry(name.to_owned()).or_insert(0usize) += 1;
        }
    }
    names
}

type ExternalFiles = HashMap<String, Option<ScopedFile>>;

fn external_path<'a>(
    path: &Path,
    name: Option<&str>,
    files: &'a mut Option<ExternalFiles>,
) -> std::io::Result<Option<&'a ScopedFile>> {
    let Some(name) = name else { return Ok(None) };
    if files.is_none() {
        *files = Some(external_files(path)?);
    }
    Ok(files
        .as_ref()
        .and_then(|index| index.get(name))
        .and_then(Option::as_ref))
}

fn resolve_attachment_payload(
    external_path: Option<&ScopedFile>,
    embedded_bytes: &[u8],
    include_attachment_content: bool,
) -> Result<(u64, Option<Vec<u8>>), MailMcpError> {
    if !embedded_bytes.is_empty() {
        return Ok((
            embedded_bytes.len() as u64,
            include_attachment_content.then(|| embedded_bytes.to_vec()),
        ));
    }
    let Some(selected) = external_path else {
        return Ok((0, None));
    };
    let size = selected.len();
    if !include_attachment_content || size > MAX_EXTERNAL_ATTACHMENT_BYTES {
        selected.verify()?;
        return Ok((size, None));
    }
    let bytes = read_bounded(selected.open()?, MAX_EXTERNAL_ATTACHMENT_BYTES)?
        .ok_or_else(|| too_large(MAX_EXTERNAL_ATTACHMENT_BYTES))?;
    selected.verify()?;
    Ok((bytes.len() as u64, Some(bytes)))
}

// Mail may number attachment directories by MIME part or by attachment.
// Require one matching filename on each side, even for an exact numeric path.
fn external_files(emlx_path: &Path) -> std::io::Result<ExternalFiles> {
    let mut files = HashMap::new();
    let Some(dir) = external_attachments_message_dir(emlx_path) else {
        return Ok(files);
    };
    let Some(root) = dir.parent().and_then(Path::parent) else {
        return Ok(files);
    };
    if !dir.try_exists()? || !check_local_file_tree(root, &dir)? {
        return Ok(files);
    }
    for entry in WalkDir::new(&dir) {
        let entry = entry.map_err(std::io::Error::from)?;
        if entry.file_type().is_file()
            && check_local_file_tree(root, entry.path())?
            && let Some(name) = entry.file_name().to_str()
        {
            let file = ScopedFile::new(root, entry.path(), entry.path().symlink_metadata()?);
            files
                .entry(name.to_owned())
                .and_modify(|candidate| *candidate = None)
                .or_insert(Some(file));
        }
    }
    Ok(files)
}

fn external_attachments_message_dir(emlx_path: &Path) -> Option<PathBuf> {
    let messages_dir = emlx_path
        .ancestors()
        .find(|ancestor| ancestor.file_name().and_then(|name| name.to_str()) == Some("Messages"))?;
    let attachments_root = messages_dir.parent()?.join("Attachments");
    let message_storage_id = emlx_message_storage_id(emlx_path)?;
    Some(attachments_root.join(message_storage_id))
}

pub(super) fn emlx_message_storage_id(emlx_path: &Path) -> Option<&str> {
    if !emlx_path.extension()?.eq_ignore_ascii_case("emlx") {
        return None;
    }
    let base = emlx_path.file_stem()?.to_str()?;
    let stem = match base.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("partial") => stem,
        _ => base,
    };
    (!stem.is_empty() && stem != "." && stem != "..").then_some(stem)
}

/// Return the filename only when it is a single, plain path component.
///
/// Rejecting separators, `.`/`..` components, and NUL keeps the external
/// attachment lookup confined to the message's own attachment directory.
fn sanitize_attachment_filename(name: &str) -> Option<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return None;
    }
    Some(trimmed)
}

fn content_type_to_mime(content_type: &mail_parser::ContentType<'_>) -> String {
    match content_type.subtype() {
        Some(subtype) => format!("{}/{}", content_type.ctype(), subtype),
        None => content_type.ctype().to_string(),
    }
}

/// Convert raw attachments to domain `AttachmentMeta`.
#[must_use]
pub fn raw_attachments_to_meta(
    message_rowid: i64,
    raw_attachments: &[RawAttachment],
) -> Vec<AttachmentMeta> {
    raw_attachments
        .iter()
        .enumerate()
        .map(|(index, raw)| AttachmentMeta {
            id: format!("{message_rowid}:{index}"),
            filename: raw
                .filename
                .clone()
                .unwrap_or_else(|| "unnamed".to_string()),
            mime_type: raw.mime_type.clone(),
            size_bytes: raw.size_bytes,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn parse_simple_emlx() {
        let temp_dir = TempDir::new().unwrap();
        let emlx_path = temp_dir.path().join("test.emlx");

        // Create a minimal .emlx file
        let email_content = b"From: sender@example.com
To: recipient@example.com
Subject: Test
Date: Mon, 1 Jan 2024 00:00:00 +0000
Content-Type: text/plain; charset=utf-8

Hello, World!
";
        let byte_count = email_content.len();
        let emlx_content = format!("{byte_count}\n{}", String::from_utf8_lossy(email_content));
        fs::write(&emlx_path, emlx_content).unwrap();

        let result = parse_emlx(&emlx_path).unwrap();
        assert_eq!(result.body_text, Some("Hello, World!\n".to_string()));
        assert!(result.attachments.is_empty());
    }

    #[test]
    fn parse_multipart_emlx_with_attachment() {
        let temp_dir = TempDir::new().unwrap();
        let emlx_path = temp_dir.path().join("multipart.emlx");

        let email_content = concat!(
            "From: sender@example.com\n",
            "To: recipient@example.com\n",
            "Subject: =?UTF-8?Q?Quarterly_=E2=9C=85?=\n",
            "MIME-Version: 1.0\n",
            "Content-Type: multipart/mixed; boundary=\"boundary\"\n",
            "\n",
            "--boundary\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "\n",
            "Hello multipart world\n",
            "--boundary\n",
            "Content-Type: text/plain; name=\"notes.txt\"\n",
            "Content-Disposition: attachment; filename=\"notes.txt\"\n",
            "\n",
            "Attachment body\n",
            "--boundary--\n"
        );
        let emlx_content = format!("{}\n{}", email_content.len(), email_content);
        fs::write(&emlx_path, emlx_content).unwrap();

        let result = parse_emlx(&emlx_path).unwrap();
        assert_eq!(result.body_text.as_deref(), Some("Hello multipart world"));
        assert_eq!(result.attachments.len(), 1);
        assert_eq!(result.attachments[0].filename.as_deref(), Some("notes.txt"));
        assert_eq!(result.attachments[0].mime_type, "text/plain");
        assert_eq!(
            result.attachments[0].size_bytes,
            "Attachment body".len() as u64
        );
        assert_eq!(
            result.attachments[0].content.as_deref(),
            Some(b"Attachment body".as_slice())
        );
    }

    #[test]
    fn parse_emlx_not_found_returns_error() {
        let temp_dir = TempDir::new().unwrap();
        let emlx_path = temp_dir.path().join("nonexistent.emlx");

        let result = parse_emlx(&emlx_path);
        std::assert_matches!(result, Err(MailMcpError::BodyFileNotFound { .. }));
    }

    #[test]
    fn parse_emlx_without_attachment_content_keeps_attachment_sizes() {
        let temp_dir = TempDir::new().unwrap();
        let emlx_path = temp_dir.path().join("metadata_only.emlx");

        let email_content = concat!(
            "From: sender@example.com\n",
            "To: recipient@example.com\n",
            "Subject: Metadata only\n",
            "MIME-Version: 1.0\n",
            "Content-Type: multipart/mixed; boundary=\"boundary\"\n",
            "\n",
            "--boundary\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "\n",
            "Body text\n",
            "--boundary\n",
            "Content-Type: text/plain; name=\"notes.txt\"\n",
            "Content-Disposition: attachment; filename=\"notes.txt\"\n",
            "\n",
            "Attachment payload\n",
            "--boundary--\n"
        );
        let emlx_content = format!("{}\n{}", email_content.len(), email_content);
        fs::write(&emlx_path, emlx_content).unwrap();

        let result = parse_emlx_without_attachment_content(&emlx_path).unwrap();
        assert_eq!(result.body_text.as_deref(), Some("Body text"));
        assert_eq!(result.attachments.len(), 1);
        assert_eq!(result.attachments[0].filename.as_deref(), Some("notes.txt"));
        assert_eq!(
            result.attachments[0].size_bytes,
            "Attachment payload".len() as u64
        );
        assert_eq!(result.attachments[0].content, None);
    }

    #[test]
    fn parse_emlx_invalid_byte_count() {
        let temp_dir = TempDir::new().unwrap();
        let emlx_path = temp_dir.path().join("invalid.emlx");

        // Invalid: byte count is not a number
        let emlx_content = "not_a_number\nFrom: test@example.com\n\nBody";
        fs::write(&emlx_path, emlx_content).unwrap();

        let result = parse_emlx(&emlx_path);
        std::assert_matches!(result, Err(MailMcpError::BodyFileNotFound { .. }));
    }

    #[test]
    fn parse_emlx_missing_newline_after_byte_count() {
        let temp_dir = TempDir::new().unwrap();
        let emlx_path = temp_dir.path().join("missing_newline.emlx");

        // Invalid: no newline after byte count
        let emlx_content = "100From: test@example.com\n\nBody";
        fs::write(&emlx_path, emlx_content).unwrap();

        let result = parse_emlx(&emlx_path);
        std::assert_matches!(result, Err(MailMcpError::BodyFileNotFound { .. }));
    }

    #[test]
    fn parse_emlx_byte_count_exceeds_file_size() {
        let temp_dir = TempDir::new().unwrap();
        let emlx_path = temp_dir.path().join("truncated.emlx");

        // Byte count says 1000 but file is shorter
        let emlx_content = "1000\nFrom: test@example.com\n\nBody";
        fs::write(&emlx_path, emlx_content).unwrap();

        let result = parse_emlx(&emlx_path);
        std::assert_matches!(result, Err(MailMcpError::BodyFileNotFound { .. }));
    }

    #[test]
    fn parse_simple_emlx_with_html_body() {
        let temp_dir = TempDir::new().unwrap();
        let emlx_path = temp_dir.path().join("html.emlx");

        let email_content = concat!(
            "From: sender@example.com\n",
            "To: recipient@example.com\n",
            "Subject: HTML Email\n",
            "MIME-Version: 1.0\n",
            "Content-Type: text/html; charset=utf-8\n",
            "\n",
            "<html><body><p>Hello HTML!</p></body></html>\n"
        );
        let emlx_content = format!("{}\n{}", email_content.len(), email_content);
        fs::write(&emlx_path, emlx_content).unwrap();

        let result = parse_emlx(&emlx_path).unwrap();
        assert!(result.body_html.is_some());
        assert!(
            result.body_text.is_none(),
            "HTML transformation must retain provenance"
        );
    }

    #[test]
    fn parse_emlx_with_inline_attachment() {
        let temp_dir = TempDir::new().unwrap();
        let emlx_path = temp_dir.path().join("inline.emlx");

        let email_content = concat!(
            "From: sender@example.com\n",
            "To: recipient@example.com\n",
            "Subject: Inline attachment\n",
            "MIME-Version: 1.0\n",
            "Content-Type: multipart/related; boundary=\"boundary\"\n",
            "\n",
            "--boundary\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "\n",
            "Body with inline image\n",
            "--boundary\n",
            "Content-Type: image/png; name=\"image.png\"\n",
            "Content-Disposition: inline; filename=\"image.png\"\n",
            "Content-Transfer-Encoding: base64\n",
            "\n",
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==\n",
            "--boundary--\n"
        );
        let emlx_content = format!("{}\n{}", email_content.len(), email_content);
        fs::write(&emlx_path, emlx_content).unwrap();

        let result = parse_emlx(&emlx_path).unwrap();
        assert_eq!(result.attachments.len(), 1);
        assert!(result.attachments[0].is_inline);
        assert_eq!(result.attachments[0].filename.as_deref(), Some("image.png"));
        assert_eq!(result.attachments[0].mime_type, "image/png");
    }

    #[test]
    fn parse_emlx_reads_external_attachment_payload_from_apple_mail_storage() {
        let temp_dir = TempDir::new().unwrap();
        let messages_dir = temp_dir.path().join("Inbox.mbox").join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();
        let emlx_path = messages_dir.join("195854.partial.emlx");

        let email_content = concat!(
            "From: sender@example.com\n",
            "To: recipient@example.com\n",
            "Subject: External attachment\n",
            "MIME-Version: 1.0\n",
            "Content-Type: multipart/mixed; boundary=\"boundary\"\n",
            "\n",
            "--boundary\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "\n",
            "Body text\n",
            "--boundary\n",
            "Content-Transfer-Encoding: base64\n",
            "Content-Disposition: attachment; filename=\"notes.txt\"\n",
            "Content-Type: text/plain; name=\"notes.txt\"\n",
            "X-Apple-Content-Length: 17\n",
            "\n",
            "\n",
            "--boundary--\n"
        );
        let emlx_content = format!("{}\n{}", email_content.len(), email_content);
        fs::write(&emlx_path, emlx_content).unwrap();

        let attachment_dir = temp_dir
            .path()
            .join("Inbox.mbox")
            .join("Attachments")
            .join("195854")
            .join("1");
        fs::create_dir_all(&attachment_dir).unwrap();
        fs::write(attachment_dir.join("notes.txt"), b"external payload").unwrap();

        let result = parse_emlx(&emlx_path).unwrap();
        assert_eq!(result.attachments.len(), 1);
        assert_eq!(result.attachments[0].size_bytes, 16);
        assert_eq!(
            result.attachments[0].content.as_deref(),
            Some(b"external payload".as_slice())
        );
    }

    #[test]
    fn missing_external_attachment_when_another_index_has_same_name_then_withholds() {
        let home = TempDir::new().unwrap();
        let dir = home.path().join("Inbox.mbox");
        fs::create_dir_all(dir.join("Messages")).unwrap();
        fs::create_dir_all(dir.join("Attachments/1/2")).unwrap();
        fs::write(dir.join("Attachments/1/2/notes.txt"), "second attachment").unwrap();
        let email = "Content-Type: multipart/mixed; boundary=b\n\n--b\nContent-Type: text/plain\n\nBody\n--b\nContent-Type: text/plain\nContent-Disposition: attachment; filename=notes.txt\n\n\n--b\nContent-Type: text/plain\nContent-Disposition: attachment; filename=notes.txt\n\n\n--b--\n";
        let path = dir.join("Messages/1.emlx");
        fs::write(&path, format!("{}\n{email}", email.len())).unwrap();
        let parsed = parse_emlx(&path).unwrap();
        assert_eq!(parsed.attachments.len(), 2);
        assert!(parsed.attachments[0].content.is_none());
        assert!(parsed.attachments[1].content.is_none());
        fs::create_dir_all(dir.join("Attachments/1/3")).unwrap();
        fs::write(dir.join("Attachments/1/3/notes.txt"), "ambiguous").unwrap();
        let parsed = parse_emlx(&path).unwrap();
        assert!(parsed.attachments.iter().all(|a| a.content.is_none()));
    }

    #[test]
    fn external_attachments_resolve_unique_names_in_either_numbering_scheme() {
        for start in [1, 2] {
            let home = TempDir::new().unwrap();
            let dir = home.path();
            fs::create_dir_all(dir.join("Messages")).unwrap();
            let mut email = String::from(
                "Content-Type: multipart/mixed; boundary=b\n\n--b\nContent-Type: text/plain\n\nBody\n",
            );
            for (index, name) in ["a.txt", "b.txt"].iter().enumerate() {
                let part = dir.join(format!("Attachments/1/{}", index + start));
                fs::create_dir_all(&part).unwrap();
                fs::write(part.join(name), name).unwrap();
                email.push_str(&format!("--b\nContent-Type: text/plain\nContent-Disposition: attachment; filename={name}\n\n\n"));
            }
            email.push_str("--b--\n");
            let path = dir.join("Messages/1.emlx");
            fs::write(&path, format!("{}\n{email}", email.len())).unwrap();
            let selected = parse_emlx_internal(&path, Payloads::Only(1)).expect("second only");
            assert_eq!(selected.attachments.len(), 1);
            assert_eq!(
                selected.attachments[0].content.as_deref(),
                Some(b"b.txt".as_slice())
            );
            let parsed = parse_emlx(&path).unwrap();
            assert_eq!(
                parsed.attachments[0].content.as_deref(),
                Some(b"a.txt".as_slice())
            );
            assert_eq!(
                parsed.attachments[1].content.as_deref(),
                Some(b"b.txt".as_slice())
            );
        }
    }

    #[test]
    fn disappearing_candidate_cannot_be_treated_as_a_successful_uniqueness_check() {
        let home = TempDir::new().unwrap();
        let path = home.path().join("notes.txt");
        let err = check_local_file_tree(home.path(), &path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn external_lookup_propagates_directory_errors() {
        let home = TempDir::new().unwrap();
        fs::write(home.path().join("Attachments"), b"not a directory").unwrap();
        let err = external_files(&home.path().join("Messages/1.emlx")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotADirectory);
    }

    #[cfg(unix)]
    #[test]
    fn external_attachment_when_symlink_leaves_mailbox_then_withholds_bytes() {
        let home = TempDir::new().unwrap();
        let messages = home.path().join("Inbox.mbox/Messages");
        fs::create_dir_all(&messages).unwrap();
        let outside = home.path().join("secret.txt");
        fs::write(&outside, "secret").unwrap();
        let dir = home.path().join("Inbox.mbox/Attachments/1/1");
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("notes.txt")).unwrap();
        assert!(
            external_files(&messages.join("1.emlx"))
                .is_ok_and(|files| !files.contains_key("notes.txt"))
        );
    }

    #[test]
    fn parse_emlx_rejects_path_traversal_in_external_attachment_filename() {
        let temp_dir = TempDir::new().unwrap();
        let messages_dir = temp_dir.path().join("Inbox.mbox").join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();
        let emlx_path = messages_dir.join("777.emlx");

        let email_content = concat!(
            "From: attacker@example.com\n",
            "To: victim@example.com\n",
            "Subject: Traversal attachment\n",
            "MIME-Version: 1.0\n",
            "Content-Type: multipart/mixed; boundary=\"boundary\"\n",
            "\n",
            "--boundary\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "\n",
            "Body text\n",
            "--boundary\n",
            "Content-Transfer-Encoding: base64\n",
            "Content-Disposition: attachment; filename=\"../../secret.txt\"\n",
            "Content-Type: text/plain; name=\"../../secret.txt\"\n",
            "X-Apple-Content-Length: 9\n",
            "\n",
            "\n",
            "--boundary--\n"
        );
        let emlx_content = format!("{}\n{}", email_content.len(), email_content);
        fs::write(&emlx_path, emlx_content).unwrap();

        let attachments_root = temp_dir.path().join("Inbox.mbox").join("Attachments");
        let attachment_dir = attachments_root.join("777").join("1");
        fs::create_dir_all(&attachment_dir).unwrap();
        // A file one level above the message's own attachment directory. A
        // naive join of the attacker-controlled filename resolves here.
        fs::write(attachments_root.join("secret.txt"), b"TOPSECRET").unwrap();

        let result = parse_emlx(&emlx_path).unwrap();
        assert_eq!(result.attachments.len(), 1);
        assert!(
            result.attachments[0].content.is_none(),
            "attachment content must not be read outside the message attachment directory, got: {:?}",
            result.attachments[0].content
        );
    }

    #[test]
    fn read_file_bounded_reads_file_within_limit() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("small.bin");
        fs::write(&path, b"0123456789ABCDEF").unwrap();

        let bytes = read_file_bounded(&path, 16).unwrap();

        assert_eq!(bytes, b"0123456789ABCDEF");
    }

    #[test]
    fn read_file_bounded_rejects_file_larger_than_limit() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("big.bin");
        fs::write(&path, vec![0u8; 32]).unwrap();

        let err = read_file_bounded(&path, 16).unwrap_err();

        std::assert_matches!(
            err, MailMcpError::Validation(ref msg) if msg.contains("too large"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn read_file_bounded_missing_file_returns_body_file_not_found() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("missing.bin");

        let err = read_file_bounded(&path, 16).unwrap_err();

        std::assert_matches!(err, MailMcpError::BodyFileNotFound { .. });
    }

    #[test]
    fn parse_emlx_without_attachment_content_uses_external_attachment_size() {
        let temp_dir = TempDir::new().unwrap();
        let messages_dir = temp_dir.path().join("Inbox.mbox").join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();
        let emlx_path = messages_dir.join("42.partial.emlx");

        let email_content = concat!(
            "From: sender@example.com\n",
            "To: recipient@example.com\n",
            "Subject: External attachment\n",
            "MIME-Version: 1.0\n",
            "Content-Type: multipart/mixed; boundary=\"boundary\"\n",
            "\n",
            "--boundary\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "\n",
            "Body text\n",
            "--boundary\n",
            "Content-Disposition: attachment; filename=\"report.pdf\"\n",
            "Content-Type: application/pdf; name=\"report.pdf\"\n",
            "X-Apple-Content-Length: 123\n",
            "\n",
            "\n",
            "--boundary--\n"
        );
        let emlx_content = format!("{}\n{}", email_content.len(), email_content);
        fs::write(&emlx_path, emlx_content).unwrap();

        let attachment_dir = temp_dir
            .path()
            .join("Inbox.mbox")
            .join("Attachments")
            .join("42")
            .join("1");
        fs::create_dir_all(&attachment_dir).unwrap();
        fs::write(attachment_dir.join("report.pdf"), b"pdf payload bytes").unwrap();

        let result = parse_emlx_without_attachment_content(&emlx_path).unwrap();
        assert_eq!(result.attachments.len(), 1);
        assert_eq!(result.attachments[0].size_bytes, 17);
        assert_eq!(result.attachments[0].content, None);
    }
    #[test]
    fn selected_inline_named_file_is_independent_of_unrelated_external_payloads() {
        let home = TempDir::new().expect("home");
        let path = home.path().join("Messages/1.emlx");
        fs::create_dir_all(path.parent().expect("messages")).expect("create");
        let email = "Content-Type: multipart/mixed; boundary=b\n\n--b\nContent-Type: text/plain\n\nBody\n--b\nContent-Type: text/plain\nContent-Disposition: attachment; filename=inline.txt\n\nSelected\n--b\nContent-Type: text/plain\nContent-Disposition: attachment; filename=other.txt\n\n\n--b--\n";
        fs::write(&path, format!("{}\n{email}", email.len())).expect("write");
        let first = parse_emlx(&path).expect("all");
        assert!(!first.attachments[0].is_inline);
        fs::write(home.path().join("Attachments"), "invalid").expect("block discovery");
        let parsed = parse_emlx_internal(&path, Payloads::Only(0)).expect("embedded");
        assert_eq!(
            parsed.attachments[0].content.as_deref(),
            Some(b"Selected".as_slice())
        );
        assert_eq!(
            parse_emlx_internal(&path, Payloads::Body)
                .expect("body")
                .body_text
                .as_deref(),
            Some("Body")
        );
        assert!(parse_emlx(&path).is_err());
    }

    #[test]
    fn external_names_are_unique_across_the_whole_message_tree() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("Attachments/1");
        fs::create_dir_all(dir.join("2/a/b/c")).expect("deep");
        fs::write(dir.join("notes.txt"), "a").expect("first");
        fs::write(dir.join("2/a/b/c/notes.txt"), "b").expect("second");
        let files = external_files(&home.path().join("Messages/1.emlx")).expect("walk");
        std::assert_matches!(files.get("notes.txt"), Some(None));
        assert!(
            external_files(&home.path().join("Messages/.emlx"))
                .expect("bad stem")
                .is_empty()
        );
    }

    #[test]
    fn external_replacement_after_enumeration_is_never_delivered() {
        let home = tempfile::TempDir::new().expect("home");
        let path = home.path().join("Attachments/1/1/item.txt");
        fs::create_dir_all(path.parent().expect("parent")).expect("attachments");
        fs::write(&path, "original").expect("initial");
        let emlx = home.path().join("Messages/1.emlx");
        let mut files = None;
        let candidate = external_path(&emlx, Some("item.txt"), &mut files).expect("scan");
        assert!(candidate.is_some());
        let other = home.path().join("other");
        fs::write(&other, "new data").expect("other");
        fs::rename(&other, path).expect("replace");
        let result = resolve_attachment_payload(candidate, &[], true);
        std::assert_matches!(result, Err(MailMcpError::Validation(_)));
    }

    #[cfg(unix)]
    #[test]
    fn external_attachment_with_another_name_outside_the_tree_is_unavailable() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("INBOX.mbox/Attachments/1/1");
        fs::create_dir_all(&dir).expect("attachments");
        let outside = home.path().join("outside");
        fs::write(&outside, b"other").expect("write fixture");
        fs::hard_link(&outside, dir.join("notes.txt")).expect("link");
        let emlx = home.path().join("INBOX.mbox/Messages/1.emlx");
        let files = external_files(&emlx).expect("scan");
        assert!(!files.contains_key("notes.txt"));
    }
}
