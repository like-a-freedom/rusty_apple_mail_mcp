//! `get_attachment_content` tool implementation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::MailConfig;
use crate::db::MailRepository;
use crate::domain::ContentFormat;
use crate::error::MailMcpError;
use crate::mail::AttachmentStore;
use crate::mail::EmlxLocator;
use crate::mail::filesystem_attachment_store::read_attachment;
use crate::server::tools::ResponseOutcome;

/// Parameters for the `get_attachment_content` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetAttachmentParams {
    /// Attachment identifier (format: "`{message_id}:{attachment_index}`")
    pub attachment_id: String,
    /// Parent message identifier (needed to locate the attachment file)
    pub message_id: String,
    /// Byte offset for content window continuation. Use 0 for the initial call.
    #[serde(default)]
    pub offset: usize,
    /// Target bytes per window (default 8192, capped at 65536). A UTF-8 character is never split.
    #[serde(default = "default_window_limit")]
    #[schemars(range(min = 1))]
    pub limit: usize,
    /// Source revision from a previous window. Pass to continue from where you left off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_revision: Option<String>,
}

fn default_window_limit() -> usize {
    crate::server::content_delivery::DEFAULT_WINDOW_BYTES
}

/// Response for `get_attachment_content` tool.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[must_use]
pub struct GetAttachmentResponse {
    pub outcome: ResponseOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment: Option<GetAttachmentResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<crate::server::content_delivery::ContentWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
}

impl GetAttachmentResponse {
    /// Create a not-found response with a guidance message.
    pub fn not_found(guidance: impl Into<String>) -> Self {
        Self {
            outcome: ResponseOutcome::NotFound,
            attachment: None,
            window: None,
            guidance: Some(guidance.into()),
        }
    }

    /// Create a partial response with a result and guidance.
    pub fn partial(result: GetAttachmentResult, guidance: impl Into<String>) -> Self {
        Self {
            outcome: ResponseOutcome::Partial,
            attachment: Some(result),
            window: None,
            guidance: Some(guidance.into()),
        }
    }

    /// Create a partial response with a result, window, and guidance.
    pub fn partial_with_window(
        result: GetAttachmentResult,
        window: crate::server::content_delivery::ContentWindow,
        guidance: impl Into<String>,
    ) -> Self {
        Self {
            outcome: ResponseOutcome::Partial,
            attachment: Some(result),
            window: Some(window),
            guidance: Some(guidance.into()),
        }
    }

    /// Create a success response with a result and window.
    pub fn success(
        result: GetAttachmentResult,
        window: crate::server::content_delivery::ContentWindow,
    ) -> Self {
        Self {
            outcome: ResponseOutcome::Success,
            attachment: Some(result),
            window: Some(window),
            guidance: None,
        }
    }
}

/// Attachment result in response.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GetAttachmentResult {
    pub id: String,
    pub filename: String,
    pub content_format: ContentFormat,
    pub content: Option<String>,
    pub extraction_method: Option<String>,
}

/// Execute `get_attachment_content` using the repository trait.
///
/// # Errors
///
/// Returns an error if the database cannot be accessed or the message file cannot be parsed.
pub fn get_attachment_content_with_conn(
    config: &MailConfig,
    repo: &dyn MailRepository,
    locator: &EmlxLocator<'_>,
    params: GetAttachmentParams,
) -> Result<GetAttachmentResponse, MailMcpError> {
    crate::server::content_delivery::validate_limit(params.limit)?;
    let key = attachment_key(&params)?;
    let (attachment, revision) = read_attachment(config, repo, locator, key)?;
    let result = GetAttachmentResult {
        id: params.attachment_id,
        filename: attachment.meta.filename,
        content_format: attachment.content_format,
        content: None,
        extraction_method: attachment.extraction_method,
    };
    let Some(text) = attachment.content else {
        if let Some(expected) = params.source_revision.as_deref() {
            crate::server::content_delivery::check_revision(&revision, expected)?;
        }
        let reason = result
            .extraction_method
            .as_deref()
            .unwrap_or("Extraction unavailable.")
            .to_owned();
        return Ok(GetAttachmentResponse::partial(result, reason));
    };
    let mime = &attachment.meta.mime_type;
    let window = crate::server::content_delivery::slice_content(
        text.as_bytes(),
        params.offset,
        params
            .limit
            .min(crate::server::content_delivery::MAX_WINDOW_BYTES),
        &revision,
        params.source_revision.as_deref().unwrap_or(&revision),
        &format!("extracted_{mime}"),
        extraction_limitations(mime),
    )?;
    Ok(deliver(result, &text, window))
}

fn attachment_key(params: &GetAttachmentParams) -> Result<(i64, usize), MailMcpError> {
    let message_id = crate::mail::message_lookup::parse_message_id(&params.message_id)?;
    let (parent, index) = params
        .attachment_id
        .split_once(':')
        .and_then(|(id, index)| Some((id.parse::<i64>().ok()?, index.parse::<usize>().ok()?)))
        .ok_or_else(|| {
            MailMcpError::Validation(
                "Invalid attachment_id format. Expected \"{message_id}:{attachment_index}\"."
                    .into(),
            )
        })?;
    if parent != message_id {
        return Err(MailMcpError::Validation(
            "attachment_id does not belong to the provided message_id.".into(),
        ));
    }
    Ok((message_id, index))
}

fn deliver(
    mut result: GetAttachmentResult,
    text: &str,
    window: crate::server::content_delivery::ContentWindow,
) -> GetAttachmentResponse {
    result.content = Some(text[window.offset..window.offset + window.bytes_returned].to_owned());
    let limitation = window.extraction_limitations.as_deref().unwrap_or_default();
    let guidance = match window.next_offset {
        Some(offset) => format!(
            "Continue with offset={offset} and source_revision=\"{}\". {limitation}",
            window.source_revision
        ),
        None if limitation.is_empty() => return GetAttachmentResponse::success(result, window),
        None => limitation.to_owned(),
    };
    GetAttachmentResponse::partial_with_window(result, window, guidance)
}

fn extraction_limitations(mime: &str) -> Option<&'static str> {
    match mime {
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some(
            "Only xl/worksheets/sheet1.xml is extracted as CSV, which may differ from workbook display order. Other worksheets, formulas and formatting are not represented.",
        ),
        "application/pdf" => Some(
            "Text extraction omits images and may lose reading order and layout. Scanned pages require OCR.",
        ),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => {
            Some("Slide text is extracted. Images, diagrams and visual layout are not represented.")
        }
        _ => None,
    }
}

/// Execute the `get_attachment_content` tool.
///
/// # Errors
///
/// Returns an error if the database cannot be opened or accessed.
pub fn get_attachment_content(
    repo: &dyn MailRepository,
    _store: &dyn AttachmentStore,
    config: &MailConfig,
    locator: &EmlxLocator<'_>,
    params: GetAttachmentParams,
) -> Result<GetAttachmentResponse, MailMcpError> {
    get_attachment_content_with_conn(config, repo, locator, params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::SqliteMailRepository;
    use crate::mail::CacheRegistry;
    use std::collections::HashMap;
    use std::fs;
    use tempfile::TempDir;

    /// Create an in-memory test database with a minimal schema and seed data.
    fn make_test_repo() -> (TempDir, SqliteMailRepository) {
        let temp_dir = TempDir::new().expect("temp dir");
        let db_path = temp_dir.path().join("test.db");
        let conn = rusqlite::Connection::open(&db_path).expect("create db");
        conn.execute_batch(
            r#"
            CREATE TABLE subjects (ROWID INTEGER PRIMARY KEY, subject TEXT);
            CREATE TABLE addresses (ROWID INTEGER PRIMARY KEY, address TEXT);
            CREATE TABLE sender_addresses (sender INTEGER PRIMARY KEY, address INTEGER REFERENCES addresses);
            CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
            CREATE TABLE attachments (
                ROWID INTEGER PRIMARY KEY,
                message INTEGER,
                attachment_id TEXT,
                name TEXT
            );
            CREATE TABLE messages (
                ROWID INTEGER PRIMARY KEY,
                subject INTEGER REFERENCES subjects,
                sender INTEGER REFERENCES sender_addresses,
                mailbox INTEGER REFERENCES mailboxes,
                date_sent INTEGER,
                date_received INTEGER,
                message_id TEXT,
                global_message_id INTEGER
            );
            CREATE TABLE message_global_data (
                ROWID INTEGER PRIMARY KEY,
                message_id INTEGER,
                message_id_header TEXT
            );

            -- Seed data
            INSERT INTO subjects VALUES (1, 'Test Subject');
            INSERT INTO addresses VALUES (1, 'sender@example.com');
            INSERT INTO sender_addresses VALUES (1, 1);
            INSERT INTO mailboxes VALUES (1, 'imap://account-a/INBOX');
            INSERT INTO message_global_data VALUES (10, 111, '<msg1@mail>');
            INSERT INTO messages VALUES (1, 1, 1, 1, 0, 0, '<msg1@mail>', 10);
            "#,
        )
        .expect("seed test schema");
        drop(conn);
        let repo = SqliteMailRepository::new(db_path).unwrap();
        (temp_dir, repo)
    }

    fn create_minimal_docx() -> Vec<u8> {
        use std::io::{Cursor, Write};

        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = zip::write::ZipWriter::new(&mut buf);
            let options = zip::write::SimpleFileOptions::default();

            zip.start_file("[Content_Types].xml", options).unwrap();
            zip.write_all(
                                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
    <Default Extension="xml" ContentType="application/xml"/>
    <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
    <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#,
                        )
                        .unwrap();

            zip.start_file("_rels/.rels", options).unwrap();
            zip.write_all(
                                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
    <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#,
                        )
                        .unwrap();

            zip.start_file("word/document.xml", options).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
    <w:body>
        <w:p>
            <w:pPr>
                <w:pStyle w:val="Heading1"/>
            </w:pPr>
            <w:r>
                <w:t>External DOCX</w:t>
            </w:r>
        </w:p>
        <w:p>
            <w:r>
                <w:t>Attachment payload</w:t>
            </w:r>
        </w:p>
    </w:body>
</w:document>"#,
            )
            .unwrap();

            zip.finish().unwrap();
        }

        buf.into_inner()
    }

    fn make_test_config(
        temp_dir: &TempDir,
        allowed_account_ids: Option<Vec<String>>,
    ) -> MailConfig {
        let mail_directory = temp_dir.path().to_path_buf();
        let mail_version = "V10".to_string();
        let db_dir = mail_directory.join(&mail_version).join("MailData");
        std::fs::create_dir_all(&db_dir).expect("mail data dir");
        std::fs::write(db_dir.join("Envelope Index"), b"sqlite placeholder").expect("db file");
        MailConfig::new(
            mail_directory,
            mail_version,
            allowed_account_ids,
            HashMap::new(),
            None,
        )
        .expect("valid config")
    }

    fn test_locator() -> EmlxLocator<'static> {
        use std::sync::LazyLock;
        static REGISTRY: LazyLock<CacheRegistry> = LazyLock::new(CacheRegistry::new);
        EmlxLocator::new(&REGISTRY)
    }

    #[test]
    fn get_attachment_content_with_conn_invalid_attachment_id_format() {
        let (temp_dir, repo) = make_test_repo();
        let config = make_test_config(&temp_dir, None);
        let params = GetAttachmentParams {
            attachment_id: "invalid".to_string(),
            message_id: "1".to_string(),
            offset: 0,
            limit: crate::server::content_delivery::DEFAULT_WINDOW_BYTES,
            source_revision: None,
        };

        let err =
            get_attachment_content_with_conn(&config, &repo, &test_locator(), params).unwrap_err();

        std::assert_matches!(err, MailMcpError::Validation(_));
        assert!(err.to_string().contains("Invalid attachment_id format"));
    }

    #[test]
    fn get_attachment_content_with_conn_message_not_found() {
        let (temp_dir, repo) = make_test_repo();
        let config = make_test_config(&temp_dir, None);
        let params = GetAttachmentParams {
            attachment_id: "999:0".to_string(),
            message_id: "999".to_string(),
            offset: 0,
            limit: crate::server::content_delivery::DEFAULT_WINDOW_BYTES,
            source_revision: None,
        };

        let err =
            get_attachment_content_with_conn(&config, &repo, &test_locator(), params).unwrap_err();

        std::assert_matches!(err, MailMcpError::MessageNotFound { .. });
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn get_attachment_content_with_conn_out_of_scope_is_indistinguishable_from_not_found() {
        let (temp_dir, repo) = make_test_repo();
        let config = make_test_config(&temp_dir, Some(vec!["ews://other-account".to_string()]));
        let blocked_params = GetAttachmentParams {
            attachment_id: "1:0".to_string(),
            message_id: "1".to_string(),
            offset: 0,
            limit: crate::server::content_delivery::DEFAULT_WINDOW_BYTES,
            source_revision: None,
        };
        let missing_params = GetAttachmentParams {
            attachment_id: "999:0".to_string(),
            message_id: "999".to_string(),
            ..blocked_params.clone()
        };

        let blocked_err =
            get_attachment_content_with_conn(&config, &repo, &test_locator(), blocked_params)
                .unwrap_err();
        let missing_err =
            get_attachment_content_with_conn(&config, &repo, &test_locator(), missing_params)
                .unwrap_err();

        std::assert_matches!(blocked_err, MailMcpError::MessageNotFound { ref id } if id == "1");
        std::assert_matches!(missing_err, MailMcpError::MessageNotFound { ref id } if id == "999");
        assert_eq!(
            crate::error::ErrorKind::from(&blocked_err),
            crate::error::ErrorKind::from(&missing_err)
        );
        assert_eq!(
            blocked_err.to_string().replace('1', "<ID>"),
            missing_err.to_string().replace("999", "<ID>")
        );
    }

    #[test]
    fn get_attachment_content_with_conn_attachment_not_found() {
        let (_temp_dir, repo) = make_test_repo();
        let temp_dir2 = TempDir::new().unwrap();
        let config = make_test_config(&temp_dir2, None);
        let params = GetAttachmentParams {
            attachment_id: "1:0".to_string(),
            message_id: "1".to_string(),
            offset: 0,
            limit: crate::server::content_delivery::DEFAULT_WINDOW_BYTES,
            source_revision: None,
        };

        // Create a fake .emlx file without attachments
        let mail_dir = temp_dir2
            .path()
            .join("V10")
            .join("account-a")
            .join("INBOX.mbox")
            .join("Messages");
        fs::create_dir_all(&mail_dir).unwrap();
        let emlx_path = mail_dir.join("1.emlx");
        let email_content = concat!(
            "From: sender@example.com\n",
            "To: recipient@example.com\n",
            "Subject: Test Subject\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "\n",
            "Hello, World!\n"
        );
        let emlx_content = format!("{}\n{}", email_content.len(), email_content);
        fs::write(&emlx_path, emlx_content).unwrap();

        let err =
            get_attachment_content_with_conn(&config, &repo, &test_locator(), params).unwrap_err();

        std::assert_matches!(err, MailMcpError::AttachmentNotFound { .. });
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn get_attachment_content_with_conn_success_text_attachment() {
        let (_temp_dir, repo) = make_test_repo();
        let temp_dir2 = TempDir::new().unwrap();
        let config = make_test_config(&temp_dir2, None);
        let params = GetAttachmentParams {
            attachment_id: "1:0".to_string(),
            message_id: "1".to_string(),
            offset: 0,
            limit: crate::server::content_delivery::DEFAULT_WINDOW_BYTES,
            source_revision: None,
        };

        // Create a fake .emlx file with a text attachment
        let mail_dir = temp_dir2
            .path()
            .join("V10")
            .join("account-a")
            .join("INBOX.mbox")
            .join("Messages");
        fs::create_dir_all(&mail_dir).unwrap();
        let emlx_path = mail_dir.join("1.emlx");
        let email_content = concat!(
            "From: sender@example.com\n",
            "To: recipient@example.com\n",
            "Subject: Test Subject\n",
            "MIME-Version: 1.0\n",
            "Content-Type: multipart/mixed; boundary=\"boundary\"\n",
            "\n",
            "--boundary\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "\n",
            "Hello from body\n",
            "--boundary\n",
            "Content-Type: text/plain; name=\"notes.txt\"\n",
            "Content-Disposition: attachment; filename=\"notes.txt\"\n",
            "\n",
            "Attachment content\n",
            "--boundary--\n"
        );
        let emlx_content = format!("{}\n{}", email_content.len(), email_content);
        fs::write(&emlx_path, emlx_content).unwrap();

        let response =
            get_attachment_content_with_conn(&config, &repo, &test_locator(), params).unwrap();

        assert_eq!(response.outcome, ResponseOutcome::Success);
        assert!(response.attachment.is_some());
        let attachment = response.attachment.unwrap();
        assert_eq!(attachment.filename, "notes.txt");
        assert_eq!(attachment.content_format, ContentFormat::ExtractedText);
        assert_eq!(attachment.content.as_deref(), Some("Attachment content"));
        assert_eq!(attachment.extraction_method.as_deref(), Some("extracted"));
    }

    #[test]
    fn get_attachment_content_with_conn_success_binary_attachment() {
        let (_temp_dir, repo) = make_test_repo();
        let temp_dir2 = TempDir::new().unwrap();
        let config = make_test_config(&temp_dir2, None);
        let params = GetAttachmentParams {
            attachment_id: "1:0".to_string(),
            message_id: "1".to_string(),
            offset: 0,
            limit: crate::server::content_delivery::DEFAULT_WINDOW_BYTES,
            source_revision: None,
        };

        // Create a fake .emlx file with a binary attachment (image)
        let mail_dir = temp_dir2
            .path()
            .join("V10")
            .join("account-a")
            .join("INBOX.mbox")
            .join("Messages");
        fs::create_dir_all(&mail_dir).unwrap();
        let emlx_path = mail_dir.join("1.emlx");
        let email_content = concat!(
            "From: sender@example.com\n",
            "To: recipient@example.com\n",
            "Subject: Test Subject\n",
            "MIME-Version: 1.0\n",
            "Content-Type: multipart/mixed; boundary=\"boundary\"\n",
            "\n",
            "--boundary\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "\n",
            "Hello from body\n",
            "--boundary\n",
            "Content-Type: image/png; name=\"image.png\"\n",
            "Content-Disposition: attachment; filename=\"image.png\"\n",
            "\n",
            "fake image data\n",
            "--boundary--\n"
        );
        let emlx_content = format!("{}\n{}", email_content.len(), email_content);
        fs::write(&emlx_path, emlx_content).unwrap();

        let response =
            get_attachment_content_with_conn(&config, &repo, &test_locator(), params).unwrap();

        // Should return partial status with guidance about OCR
        assert_eq!(response.outcome, ResponseOutcome::Partial);
        assert!(response.attachment.is_some());
        let attachment = response.attachment.unwrap();
        assert_eq!(attachment.filename, "image.png");
        assert_eq!(attachment.content_format, ContentFormat::NotAvailable);
        assert!(attachment.content.is_none());
        assert!(attachment.extraction_method.is_some());
        assert!(response.guidance.is_some());
    }

    #[test]
    fn get_attachment_content_with_conn_falls_back_to_external_apple_mail_attachment() {
        let (temp_dir, _repo) = make_test_repo();
        // Add attachment to the database via direct connection
        let db_path = temp_dir.path().join("test.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO attachments (ROWID, message, attachment_id, name) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![1_i64, 1_i64, "2", "Test Document.docx"],
            )
            .unwrap();
            drop(conn);
        }
        // Re-create repo to pick up new data
        let repo = SqliteMailRepository::new(&db_path).unwrap();

        let temp_dir2 = TempDir::new().unwrap();
        let config = make_test_config(&temp_dir2, None);
        let params = GetAttachmentParams {
            attachment_id: "1:0".to_string(),
            message_id: "1".to_string(),
            offset: 0,
            limit: crate::server::content_delivery::DEFAULT_WINDOW_BYTES,
            source_revision: None,
        };

        let docx_bytes = create_minimal_docx();

        let mail_dir = temp_dir2
            .path()
            .join("V10")
            .join("account-a")
            .join("INBOX.mbox");
        let messages_dir = mail_dir.join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();

        let emlx_path = messages_dir.join("1.partial.emlx");
        let email_content = concat!(
            "From: sender@example.com\n",
            "To: recipient@example.com\n",
            "Subject: Test Subject\n",
            "MIME-Version: 1.0\n",
            "Content-Type: multipart/mixed; boundary=\"boundary\"\n",
            "\n",
            "--boundary\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "\n",
            "Hello from body\n",
            "--boundary\n",
            "Content-Transfer-Encoding: base64\n",
            "Content-Disposition: attachment; filename=\"Test Document.docx\"\n",
            "Content-Type: application/vnd.openxmlformats-officedocument.wordprocessingml.document; name=\"Test Document.docx\"\n",
            "X-Apple-Content-Length: 2048\n",
            "\n",
            "\n",
            "--boundary--\n"
        );
        let emlx_content = format!("{}\n{}", email_content.len(), email_content);
        fs::write(&emlx_path, emlx_content).unwrap();

        let attachment_path = mail_dir
            .join("Attachments")
            .join("1")
            .join("2")
            .join("Test Document.docx");
        fs::create_dir_all(attachment_path.parent().unwrap()).unwrap();
        fs::write(&attachment_path, &docx_bytes).unwrap();

        let response =
            get_attachment_content_with_conn(&config, &repo, &test_locator(), params.clone())
                .unwrap();

        let revision = response.window.as_ref().unwrap().source_revision.clone();
        let mut changed = docx_bytes;
        changed.extend_from_slice(b"changed external payload");
        fs::write(&attachment_path, changed).unwrap();
        let continued = GetAttachmentParams {
            source_revision: Some(revision),
            ..params
        };
        let stale = get_attachment_content_with_conn(&config, &repo, &test_locator(), continued)
            .unwrap_err();
        assert!(stale.to_string().contains("revision mismatch"));
        assert_eq!(response.outcome, ResponseOutcome::Success);
        let attachment = response.attachment.expect("attachment result");
        assert_eq!(attachment.content_format, ContentFormat::ExtractedText);
        assert_eq!(attachment.extraction_method.as_deref(), Some("extracted"));
        let content = attachment.content.expect("extracted content");
        assert!(
            content.contains("External DOCX"),
            "unexpected content: {content}"
        );
        assert!(
            content.contains("Attachment payload"),
            "unexpected content: {content}"
        );
    }
    #[test]
    fn xlsx_window_when_delivery_complete_then_discloses_missing_sheets() {
        use std::io::{Cursor, Write};
        let (_db, repo) = make_test_repo();
        let home = TempDir::new().unwrap();
        let config = make_test_config(&home, None);
        let dir = home.path().join("V10/account-a/INBOX.mbox");
        fs::create_dir_all(dir.join("Messages")).unwrap();
        let email = "Content-Type: multipart/mixed; boundary=b\n\n--b\nContent-Type: text/plain\n\nBody\n--b\nContent-Type: application/vnd.openxmlformats-officedocument.spreadsheetml.sheet\nContent-Disposition: attachment; filename=test.xlsx\n\n\n--b--\n";
        fs::write(
            dir.join("Messages/1.emlx"),
            format!("{}\n{email}", email.len()),
        )
        .unwrap();
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (sheet, value) in [(1, 111), (2, 222)] {
            archive
                .start_file(
                    format!("xl/worksheets/sheet{sheet}.xml"),
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
            write!(archive,"<worksheet><sheetData><row><c r=\"A1\"><v>{value}</v></c></row></sheetData></worksheet>").unwrap();
        }
        let path = dir.join("Attachments/1/1/test.xlsx");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, archive.finish().unwrap().into_inner()).unwrap();
        let params = GetAttachmentParams {
            message_id: "1".into(),
            attachment_id: "1:0".into(),
            offset: 0,
            limit: 8192,
            source_revision: None,
        };
        let response =
            get_attachment_content_with_conn(&config, &repo, &test_locator(), params).unwrap();
        assert_eq!(response.outcome, ResponseOutcome::Partial);
        let window = response.window.unwrap();
        assert!(window.complete);
        assert!(window.next_offset.is_none());
        assert!(
            window
                .extraction_limitations
                .unwrap()
                .contains("xl/worksheets/sheet1.xml")
        );
        assert!(response.guidance.unwrap().contains("Other worksheets"));
        assert_eq!(response.attachment.unwrap().content.as_deref(), Some("111"));
    }
    #[test]
    fn changed_attachment_invalidates_continuation_even_when_extraction_fails() {
        let (_db, repo) = make_test_repo();
        let home = TempDir::new().expect("home");
        let config = make_test_config(&home, None);
        let dir = home.path().join("V10/account-a/INBOX.mbox");
        fs::create_dir_all(dir.join("Messages")).expect("mailbox");
        let email = "Content-Type: multipart/mixed; boundary=b\n\n--b\nContent-Type: text/plain\n\nBody\n--b\nContent-Type: text/plain\nContent-Disposition: attachment; filename=test.txt\n\n\n--b--\n";
        fs::write(
            dir.join("Messages/1.emlx"),
            format!("{}\n{email}", email.len()),
        )
        .expect("message");
        let path = dir.join("Attachments/1/1/test.txt");
        fs::create_dir_all(path.parent().expect("parent")).expect("directory");
        fs::write(&path, "original").expect("payload");
        let read =
            |params| get_attachment_content_with_conn(&config, &repo, &test_locator(), params);
        let mut params = GetAttachmentParams {
            message_id: "1".into(),
            attachment_id: "1:0".into(),
            limit: 3,
            offset: 0,
            source_revision: None,
        };
        let window = read(params.clone()).expect("first").window.expect("window");
        params.source_revision = Some(window.source_revision);
        params.offset = window.next_offset.expect("more");
        fs::write(path, [0xff; 8]).expect("replace");
        assert!(
            read(params)
                .expect_err("stale")
                .to_string()
                .contains("revision mismatch")
        );
    }
}
