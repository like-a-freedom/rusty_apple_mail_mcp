//! `get_message` tool implementation.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::MailConfig;
use crate::db::MailRepository;
use crate::domain::AttachmentMeta;
use crate::error::MailMcpError;
use crate::mail::AttachmentStore;
use crate::mail::EmlxLocator;
use crate::mail::message_lookup::{load_accessible_message, locate_message_file};
use crate::mail::parser::{MessageParts, Payloads, read_parts};
use crate::mail::raw_attachments_to_meta;
use crate::server::content_delivery::WindowRequest;
use crate::server::tools::ResponseOutcome;

/// Parameters for the `get_message` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetMessageParams {
    /// Stable message identifier (from search results)
    pub message_id: String,
    /// Include message body (default true)
    #[serde(default = "default_true")]
    pub include_body: bool,
    /// Include attachment list (default true)
    #[serde(default = "default_true")]
    pub include_attachments_summary: bool,
    /// Include To/CC recipients lists (default false).
    /// Enable when you need to check who received the message.
    #[serde(default)]
    pub include_recipients: bool,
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

fn default_true() -> bool {
    true
}

fn default_window_limit() -> usize {
    crate::server::content_delivery::DEFAULT_WINDOW_BYTES
}

/// Response for `get_message` tool.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[must_use]
pub struct GetMessageResponse {
    pub outcome: ResponseOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<GetMessageResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<crate::server::content_delivery::ContentWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
}

impl GetMessageResponse {
    /// Create a not-found response with a guidance message.
    pub fn not_found(guidance: impl Into<String>) -> Self {
        Self {
            outcome: ResponseOutcome::NotFound,
            message: None,
            window: None,
            guidance: Some(guidance.into()),
        }
    }

    /// Create a partial response with a result and guidance.
    pub fn partial(result: GetMessageResult, guidance: impl Into<String>) -> Self {
        Self {
            outcome: ResponseOutcome::Partial,
            message: Some(result),
            window: None,
            guidance: Some(guidance.into()),
        }
    }

    /// Create a partial response with a result, window, and guidance.
    pub fn partial_with_window(
        result: GetMessageResult,
        window: crate::server::content_delivery::ContentWindow,
        guidance: impl Into<String>,
    ) -> Self {
        Self {
            outcome: ResponseOutcome::Partial,
            message: Some(result),
            window: Some(window),
            guidance: Some(guidance.into()),
        }
    }

    /// Create a success response with a result and window.
    pub fn success(
        result: GetMessageResult,
        window: crate::server::content_delivery::ContentWindow,
    ) -> Self {
        Self {
            outcome: ResponseOutcome::Success,
            message: Some(result),
            window: Some(window),
            guidance: None,
        }
    }
}

/// Message result in `get_message` response.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GetMessageResult {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id_header: Option<String>,
    pub subject: String,
    pub from: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cc: Vec<String>,
    pub date_sent: Option<String>,
    pub date_received: Option<String>,
    pub body: Option<String>,
    pub attachments: Vec<AttachmentMeta>,
}

#[derive(Debug)]
struct MessageRequest<'a> {
    id: i64,
    body: Option<WindowRequest<'a>>,
    payloads: Payloads,
}

impl<'a> MessageRequest<'a> {
    fn parse(params: &'a GetMessageParams) -> Result<Self, MailMcpError> {
        let request = WindowRequest::new(
            params.offset,
            params.limit,
            params.source_revision.as_deref(),
        )?;
        if !params.include_body && request.is_continuation() {
            return Err(MailMcpError::Validation(
                "Body continuation requires include_body=true.".into(),
            ));
        }
        let id = crate::mail::message_lookup::parse_message_id(&params.message_id)?;
        let payloads = if params.include_attachments_summary {
            Payloads::Metadata
        } else {
            Payloads::Body
        };
        Ok(Self {
            id,
            body: params.include_body.then_some(request),
            payloads,
        })
    }
}

/// Execute `get_message` using the repository trait.
///
/// # Errors
///
/// Returns an error if the database cannot be accessed or the message file cannot be parsed.
pub fn get_message_with_conn(
    config: &MailConfig,
    repo: &dyn MailRepository,
    locator: &EmlxLocator<'_>,
    params: GetMessageParams,
) -> Result<GetMessageResponse, MailMcpError> {
    let request = MessageRequest::parse(&params)?;
    let id = request.id;
    let read = if params.include_recipients {
        repo.message_with_recipients(id, |row| {
            crate::mail::message_lookup::is_accessible(config, row)
        })?
    } else {
        load_accessible_message(config, repo, id)?.map(|row| crate::db::MessageRead {
            row,
            recipients: Vec::new(),
        })
    };
    let Some(read) = read else {
        return Err(MailMcpError::MessageNotFound {
            id: params.message_id,
        });
    };
    if !params.include_body && !params.include_attachments_summary {
        return Ok(without_body(metadata(repo, read)?));
    }
    let path = locate_message_file(locator, config, &read.row)?;
    let result = metadata(repo, read)?;
    let Some(path) = path else {
        return unavailable(
            result,
            request.body,
            "No local message file matched this message inside the mailbox subtree. Check Mail sync status.",
        );
    };
    read_content(&path, request, result)
}

fn unavailable(
    result: GetMessageResult,
    request: Option<WindowRequest<'_>>,
    guidance: &str,
) -> Result<GetMessageResponse, MailMcpError> {
    if request.is_some_and(WindowRequest::is_continuation) {
        return Err(MailMcpError::Validation(
            "Source revision mismatch. Body unavailable. Restart at offset 0.".into(),
        ));
    }
    Ok(GetMessageResponse::partial(result, guidance))
}

fn metadata(
    repo: &dyn MailRepository,
    read: crate::db::MessageRead,
) -> Result<GetMessageResult, MailMcpError> {
    let crate::db::MessageRead { row, recipients } = read;
    let (mut to, mut cc) = (Vec::new(), Vec::new());
    for (addr, kind) in recipients {
        match kind {
            0 => to.push(addr),
            1 => cc.push(addr),
            _ => {}
        }
    }
    let epoch = repo.detect_epoch_offset()?;
    let date = |ts| crate::domain::timestamp_to_iso(ts, epoch);
    Ok(GetMessageResult {
        id: row.rowid.to_string(),
        message_id_header: row.message_id_header.or(row.message_id),
        subject: row.subject.unwrap_or_default(),
        from: row.sender.unwrap_or_default(),
        to,
        cc,
        date_sent: row.date_sent.map(date),
        date_received: row.date_received.map(date),
        body: None,
        attachments: Vec::new(),
    })
}

fn without_body(result: GetMessageResult) -> GetMessageResponse {
    GetMessageResponse {
        outcome: ResponseOutcome::Success,
        message: Some(result),
        window: None,
        guidance: None,
    }
}

fn read_content(
    path: &crate::mail::locator::LocatedMessage,
    request: MessageRequest<'_>,
    result: GetMessageResult,
) -> Result<GetMessageResponse, MailMcpError> {
    let MessageRequest { body, payloads, .. } = request;
    let (parts, source) = match read_parts(path, payloads) {
        Ok(Some(data)) => data,
        Ok(None) => {
            return unavailable(
                result,
                body,
                "File is too large to read into memory. Check the original message in Apple Mail.",
            );
        }
        Err(MailMcpError::BodyFileNotFound { .. }) => {
            return unavailable(
                result,
                body,
                "Message body file not found or unreadable. Check Mail sync status.",
            );
        }
        Err(error) => return Err(error),
    };
    deliver_parts(result, request, parts, &source)
}

fn deliver_parts(
    mut result: GetMessageResult,
    request: MessageRequest<'_>,
    parts: MessageParts,
    source: &str,
) -> Result<GetMessageResponse, MailMcpError> {
    let missing_summary = match parts.attachments {
        Ok(items) => {
            result.attachments = raw_attachments_to_meta(request.id, &items);
            false
        }
        // The summary is optional. A changed external file invalidates its metadata
        // independently of the already verified EMLX and its body revision.
        Err(
            MailMcpError::Io(_)
            | MailMcpError::BodyFileNotFound { .. }
            | MailMcpError::Validation(_),
        ) => true,
        Err(error) => return Err(error),
    };
    let mut response = match request.body {
        Some(request) => deliver_body(result, request, (parts.body_text, parts.body_html), source)?,
        None => without_body(result),
    };
    if missing_summary {
        response.outcome = ResponseOutcome::Partial;
        let note = "The attachment summary is unavailable. Check Mail sync and permissions.";
        response.guidance = Some(
            response
                .guidance
                .map_or_else(|| note.to_owned(), |g| format!("{g} {note}")),
        );
    }
    Ok(response)
}

fn deliver_body(
    mut result: GetMessageResult,
    request: WindowRequest<'_>,
    body: (Option<String>, Option<String>),
    source: &str,
) -> Result<GetMessageResponse, MailMcpError> {
    let (text, representation) = match body {
        (Some(text), _) => (text, "plain_text"),
        (None, Some(html)) => (crate::mail::html_to_markdown(&html), "markdown_html"),
        (None, None) if request.is_continuation() => {
            return unavailable(result, Some(request), "Body unavailable.");
        }
        (None, None) => return Ok(without_body(result)),
    };
    let revision = crate::mail::revision::payload_revision(text.as_bytes(), source);
    let (content, window) = request.deliver(&text, &revision, (representation, None))?;
    result.body = Some(content);
    if let Some(offset) = window.next_offset {
        let guidance = format!(
            "Content window is partial. Pass offset={offset} and source_revision=\"{}\" to continue.",
            window.source_revision
        );
        Ok(GetMessageResponse::partial_with_window(
            result, window, guidance,
        ))
    } else {
        Ok(GetMessageResponse::success(result, window))
    }
}

/// Execute the `get_message` tool.
///
/// # Errors
///
/// Returns an error if the database cannot be opened or accessed.
pub fn get_message(
    repo: &dyn MailRepository,
    _store: &dyn AttachmentStore,
    config: &MailConfig,
    locator: &EmlxLocator<'_>,
    params: GetMessageParams,
) -> Result<GetMessageResponse, MailMcpError> {
    get_message_with_conn(config, repo, locator, params)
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
            CREATE TABLE recipients (
                message INTEGER REFERENCES messages,
                address INTEGER REFERENCES addresses,
                type INTEGER
            );

            -- Seed data
            INSERT INTO subjects VALUES (1, 'Test Subject');
            INSERT INTO addresses VALUES (1, 'sender@example.com'), (2, 'recipient@example.com');
            INSERT INTO sender_addresses VALUES (1, 1);
            INSERT INTO mailboxes VALUES (1, 'imap://account-a/INBOX');
            INSERT INTO message_global_data VALUES (10, 111, '<msg1@mail>');
            INSERT INTO messages VALUES (1, 1, 1, 1, 0, 0, '<msg1@mail>', 10);
            INSERT INTO recipients VALUES (1, 2, 1);
            "#,
        )
        .expect("seed test schema");
        drop(conn);
        let repo = SqliteMailRepository::new(db_path).unwrap();
        (temp_dir, repo)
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
    fn get_message_with_conn_invalid_message_id_format() {
        let (temp_dir, repo) = make_test_repo();
        let config = make_test_config(&temp_dir, None);
        let params = GetMessageParams {
            message_id: "invalid".to_string(),
            include_body: false,
            include_attachments_summary: false,

            include_recipients: false,
            offset: 0,
            limit: crate::server::content_delivery::DEFAULT_WINDOW_BYTES,
            source_revision: None,
        };

        let err = get_message_with_conn(&config, &repo, &test_locator(), params).unwrap_err();

        std::assert_matches!(err, MailMcpError::Validation(_));
        assert!(err.to_string().contains("Invalid message_id format"));
    }

    #[test]
    fn get_message_with_conn_message_not_found() {
        let (temp_dir, repo) = make_test_repo();
        let config = make_test_config(&temp_dir, None);
        let params = GetMessageParams {
            message_id: "999".to_string(),
            include_body: false,
            include_attachments_summary: false,

            include_recipients: false,
            offset: 0,
            limit: crate::server::content_delivery::DEFAULT_WINDOW_BYTES,
            source_revision: None,
        };

        let err = get_message_with_conn(&config, &repo, &test_locator(), params).unwrap_err();

        std::assert_matches!(err, MailMcpError::MessageNotFound { .. });
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn get_message_with_conn_out_of_scope_is_indistinguishable_from_not_found() {
        let (temp_dir, repo) = make_test_repo();
        let config = make_test_config(&temp_dir, Some(vec!["ews://other-account".to_string()]));
        let blocked_params = GetMessageParams {
            message_id: "1".to_string(),
            include_body: true,
            include_attachments_summary: true,
            include_recipients: true,
            offset: 0,
            limit: crate::server::content_delivery::DEFAULT_WINDOW_BYTES,
            source_revision: None,
        };
        let missing_params = GetMessageParams {
            message_id: "999".to_string(),
            ..blocked_params.clone()
        };

        let blocked_err =
            get_message_with_conn(&config, &repo, &test_locator(), blocked_params).unwrap_err();
        let missing_err =
            get_message_with_conn(&config, &repo, &test_locator(), missing_params).unwrap_err();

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
    fn get_message_with_conn_success_no_body() {
        let (temp_dir, repo) = make_test_repo();
        let config = make_test_config(&temp_dir, None);
        let params = GetMessageParams {
            message_id: "1".to_string(),
            include_body: false,
            include_attachments_summary: false,

            include_recipients: false,
            offset: 0,
            limit: crate::server::content_delivery::DEFAULT_WINDOW_BYTES,
            source_revision: None,
        };

        let response = get_message_with_conn(&config, &repo, &test_locator(), params).unwrap();

        assert_eq!(response.outcome, ResponseOutcome::Success);
        assert!(response.message.is_some());
        let msg = response.message.unwrap();
        assert_eq!(msg.id, "1");
        assert_eq!(msg.subject, "Test Subject");
        assert_eq!(msg.from, "sender@example.com");
        assert!(msg.body.is_none());
        assert!(msg.attachments.is_empty());
    }

    #[test]
    fn get_message_with_conn_maps_apple_mail_recipient_types_zero_and_one() {
        let (temp_dir, _repo) = make_test_repo();
        // Re-open connection to add more test data
        let db_path = temp_dir.path().join("test.db");
        {
            let conn = rusqlite::Connection::open(&db_path).expect("create db");
            conn.execute("DELETE FROM recipients WHERE message = 1", [])
                .expect("clear seeded recipients");
            conn.execute(
                "INSERT INTO addresses (ROWID, address) VALUES (?1, ?2)",
                rusqlite::params![3_i64, "cc@example.com"],
            )
            .expect("insert cc address");
            conn.execute_batch(
                r#"
                INSERT INTO recipients VALUES (1, 2, 0);
                INSERT INTO recipients VALUES (1, 3, 1);
                "#,
            )
            .expect("insert recipients");
            drop(conn);
        }
        // Re-create repo to pick up new data
        let repo = SqliteMailRepository::new(&db_path).unwrap();

        let config = make_test_config(&temp_dir, None);
        let params = GetMessageParams {
            message_id: "1".to_string(),
            include_body: false,
            include_attachments_summary: false,

            include_recipients: true,
            offset: 0,
            limit: crate::server::content_delivery::DEFAULT_WINDOW_BYTES,
            source_revision: None,
        };

        let response = get_message_with_conn(&config, &repo, &test_locator(), params).unwrap();

        assert_eq!(response.outcome, ResponseOutcome::Success);
        let message = response.message.expect("message response");
        assert_eq!(message.to, vec!["recipient@example.com".to_string()]);
        assert_eq!(message.cc, vec!["cc@example.com".to_string()]);
    }

    #[test]
    fn get_message_with_conn_success_with_emlx() {
        let (_temp_dir, repo) = make_test_repo();
        let temp_dir2 = TempDir::new().unwrap();
        let config = make_test_config(&temp_dir2, None);

        // Create a fake .emlx file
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

        let params = GetMessageParams {
            message_id: "1".to_string(),
            include_body: true,
            include_attachments_summary: false,

            include_recipients: false,
            offset: 0,
            limit: crate::server::content_delivery::DEFAULT_WINDOW_BYTES,
            source_revision: None,
        };

        let response = get_message_with_conn(&config, &repo, &test_locator(), params).unwrap();

        assert_eq!(response.outcome, ResponseOutcome::Success);
        assert!(response.message.is_some());
        let msg = response.message.unwrap();
        assert!(msg.body.is_some());
        assert!(msg.body.unwrap().contains("Hello, World!"));
    }

    #[test]
    fn html_message_when_source_changes_then_returns_fresh_content_and_provenance() {
        let (_db, repo) = make_test_repo();
        let home = TempDir::new().unwrap();
        let config = make_test_config(&home, None);
        let dir = home.path().join("V10/account-a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).unwrap();
        let read = || {
            get_message_with_conn(
                &config,
                &repo,
                &test_locator(),
                GetMessageParams {
                    message_id: "1".into(),
                    include_body: true,
                    include_attachments_summary: false,
                    include_recipients: false,
                    offset: 0,
                    limit: 8192,
                    source_revision: None,
                },
            )
            .unwrap()
        };
        for body in ["Original", "Changed"] {
            let email = format!("Content-Type: text/html; charset=utf-8\n\n<p>{body}</p>");
            fs::write(dir.join("1.emlx"), format!("{}\n{email}", email.len())).unwrap();
            let response = read();
            assert_eq!(response.window.unwrap().representation, "markdown_html");
            assert!(response.message.unwrap().body.unwrap().contains(body));
        }
    }

    #[test]
    fn body_continuation_when_size_and_mtime_unchanged_then_rejects_replacement() {
        let (_db, repo) = make_test_repo();
        let home = TempDir::new().unwrap();
        let config = make_test_config(&home, None);
        let dir = home.path().join("V10/account-a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1.emlx");
        let write = |body| {
            let email = format!("Content-Type: text/plain\n\n{body}");
            fs::write(&path, format!("{}\n{email}", email.len())).unwrap();
        };
        write("Original");
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let params = GetMessageParams {
            message_id: "1".into(),
            include_body: true,
            include_attachments_summary: false,
            include_recipients: false,
            offset: 0,
            limit: 4,
            source_revision: None,
        };
        let first = get_message_with_conn(&config, &repo, &test_locator(), params.clone())
            .unwrap()
            .window
            .unwrap();
        write("Replaced");
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let next = GetMessageParams {
            offset: first.next_offset.unwrap(),
            source_revision: Some(first.source_revision),
            ..params
        };
        let error =
            get_message_with_conn(&config, &repo, &test_locator(), next.clone()).unwrap_err();
        assert!(error.to_string().contains("revision mismatch"));
        let email = "Content-Type: application/octet-stream\nContent-Disposition: attachment; filename=f.bin\n\nbytes";
        fs::write(&path, format!("{}\n{email}", email.len())).unwrap();
        let error = get_message_with_conn(&config, &repo, &test_locator(), next).unwrap_err();
        assert!(error.to_string().contains("revision mismatch"));
    }

    #[test]
    fn oversized_emlx_keeps_metadata_without_reading_payload() {
        let (_db, repo) = make_test_repo();
        let home = TempDir::new().unwrap();
        let config = make_test_config(&home, None);
        let dir = home.path().join("V10/account-a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1.emlx");
        fs::write(&path, "32\nMessage-ID: <msg1@mail>\n\nhello\n").unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(crate::mail::parser::MAX_EMLX_BYTES + 1)
            .unwrap();
        let input = serde_json::from_value(serde_json::json!({"message_id":"1"})).unwrap();
        let response = get_message_with_conn(&config, &repo, &test_locator(), input).unwrap();
        assert_eq!(response.outcome, ResponseOutcome::Partial);
        assert_eq!(response.message.unwrap().subject, "Test Subject");
        assert!(response.guidance.unwrap().contains("too large"));
    }

    #[test]
    fn html_message_when_inline_elements_then_preserves_spaces() {
        let (_db, repo) = make_test_repo();
        let home = TempDir::new().unwrap();
        let config = make_test_config(&home, None);
        let dir = home.path().join("V10/account-a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).unwrap();
        let email = "Content-Type: text/html\n\n<p>Hello <span>world</span> today</p><p>spl<span>it</span> word</p>";
        fs::write(dir.join("1.emlx"), format!("{}\n{email}", email.len())).unwrap();
        let params = GetMessageParams {
            message_id: "1".into(),
            include_body: true,
            include_attachments_summary: false,
            include_recipients: false,
            offset: 0,
            limit: 8192,
            source_revision: None,
        };
        let body = get_message_with_conn(&config, &repo, &test_locator(), params)
            .unwrap()
            .message
            .unwrap()
            .body
            .unwrap();
        assert_eq!(body, "Hello world today\n\nsplit word");
    }

    #[test]
    fn message_id_header_none_is_omitted() {
        let result = GetMessageResult {
            id: "1".into(),
            message_id_header: None,
            subject: "test".into(),
            from: "a@b.com".into(),
            to: vec![],
            cc: vec![],
            date_sent: Some("2024-01-01T00:00Z".into()),
            date_received: Some("2024-01-01T00:00Z".into()),
            body: Some("text".into()),
            attachments: vec![],
        };
        let json = serde_json::to_string(&result).unwrap();
        assert!(
            !json.contains("message_id_header"),
            "None should be omitted: {json}"
        );
    }

    #[test]
    fn message_id_header_some_is_present() {
        let result = GetMessageResult {
            id: "1".into(),
            message_id_header: Some("<abc@example.com>".into()),
            subject: "test".into(),
            from: "a@b.com".into(),
            to: vec![],
            cc: vec![],
            date_sent: Some("2024-01-01T00:00Z".into()),
            date_received: Some("2024-01-01T00:00Z".into()),
            body: Some("text".into()),
            attachments: vec![],
        };
        let json = serde_json::to_string(&result).unwrap();
        assert!(
            json.contains("message_id_header"),
            "Some should be present: {json}"
        );
    }

    #[test]
    fn to_cc_empty_omitted() {
        let result = GetMessageResult {
            id: "1".into(),
            message_id_header: None,
            subject: "test".into(),
            from: "a@b.com".into(),
            to: vec![],
            cc: vec![],
            date_sent: Some("2024-01-01T00:00Z".into()),
            date_received: Some("2024-01-01T00:00Z".into()),
            body: Some("text".into()),
            attachments: vec![],
        };
        let json = serde_json::to_string(&result).unwrap();
        assert!(
            !json.contains("\"to\""),
            "empty to should be omitted: {json}"
        );
        assert!(
            !json.contains("\"cc\""),
            "empty cc should be omitted: {json}"
        );
    }

    #[test]
    fn to_cc_nonempty_present() {
        let result = GetMessageResult {
            id: "1".into(),
            message_id_header: None,
            subject: "test".into(),
            from: "a@b.com".into(),
            to: vec!["b@b.com".into()],
            cc: vec!["c@c.com".into()],
            date_sent: Some("2024-01-01T00:00Z".into()),
            date_received: Some("2024-01-01T00:00Z".into()),
            body: Some("text".into()),
            attachments: vec![],
        };
        let json = serde_json::to_string(&result).unwrap();
        assert!(
            json.contains("\"to\""),
            "nonempty to should be present: {json}"
        );
        assert!(
            json.contains("\"cc\""),
            "nonempty cc should be present: {json}"
        );
    }

    #[test]
    fn replaced_attachment_during_summary_keeps_the_checked_body() {
        let (_home, repo) = make_test_repo();
        let row = repo.get_message(1).expect("row").expect("present");
        let read = crate::db::MessageRead {
            row,
            recipients: Vec::new(),
        };
        let result = metadata(&repo, read).expect("metadata");
        let request = MessageRequest {
            id: 1,
            body: Some(WindowRequest::new(0, 4, None).expect("body request")),
            payloads: Payloads::Metadata,
        };
        let parts = MessageParts {
            body_text: Some("Body text".into()),
            body_html: None,
            attachments: Err(MailMcpError::Validation("Attachment changed".into())),
        };
        let response = deliver_parts(result, request, parts, "revision").expect("partial body");
        assert_eq!(response.outcome, ResponseOutcome::Partial);
        assert_eq!(
            response.message.expect("message").body.as_deref(),
            Some("Body")
        );
        assert_eq!(response.window.expect("window").next_offset, Some(4));
        assert!(response.guidance.expect("advice").contains("attachment"));
    }
}
