//! MCP Server handler implementation with typed tool schemas and routing helpers.

use crate::config::{MailConfig, validate_config};
use crate::db::MailIndex;
use crate::error::MailMcpError;
use crate::mail::{CacheRegistry, EmlxLocator};
use crate::server::tools::{
    GetAttachmentParams, GetAttachmentResponse, GetMessageParams, GetMessageResponse,
    ListAccountsParams, ListAccountsResponse, SearchMessagesInput, SearchMessagesOutput,
    get_attachment_content_with_conn as tool_get_attachment,
    get_message_with_conn as tool_get_message, list_accounts_with_conn as tool_list_accounts,
    search_index as tool_search_messages,
};
use rmcp::{
    ErrorData as McpError, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
        ToolAnnotations,
    },
    service::{RequestContext, RoleServer},
};
use schemars::JsonSchema;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_WORKERS: usize = 8;
const MAX_CALLS_PER_SECOND: usize = 64;

struct CallLimits {
    slots: Arc<tokio::sync::Semaphore>,
    starts: std::sync::Mutex<std::collections::VecDeque<Instant>>,
}

impl Default for CallLimits {
    fn default() -> Self {
        Self {
            slots: Arc::new(tokio::sync::Semaphore::new(MAX_WORKERS)),
            starts: std::sync::Mutex::default(),
        }
    }
}

impl CallLimits {
    fn acquire(&self, now: Instant) -> Result<tokio::sync::OwnedSemaphorePermit, McpError> {
        let busy = || McpError::internal_error("Mail server busy. Retry after one second.", None);
        let permit = Arc::clone(&self.slots)
            .try_acquire_owned()
            .map_err(|_| busy())?;
        let mut starts = self.starts.lock().map_err(|_| busy())?;
        starts.retain(|start| now.saturating_duration_since(*start) < Duration::from_secs(1));
        if starts.len() >= MAX_CALLS_PER_SECOND {
            return Err(busy());
        }
        starts.push_back(now);
        Ok(permit)
    }
}

/// `MailMcpServer` - MCP server for Apple Mail read-only access.
#[derive(Clone)]
pub struct MailMcpServer {
    config: Arc<MailConfig>,
    index: Arc<MailIndex>,
    registry: Arc<CacheRegistry>,
    limits: Arc<CallLimits>,
}

impl MailMcpServer {
    /// Create a new `MailMcpServer` with the given configuration.
    ///
    /// # Errors
    ///
    /// Returns [`MailMcpError::Config`] if validation fails.
    pub fn new(config: MailConfig) -> Result<Self, MailMcpError> {
        let db_path = config.envelope_db_path();
        if !config.mail_directory.exists() {
            tracing::warn!(
                "mail_directory does not exist: {}",
                config.mail_directory.display()
            );
        } else if std::fs::read_dir(&config.mail_directory).is_ok_and(|mut i| i.next().is_none()) {
            tracing::warn!(
                "mail_directory is empty: {}. Apple Mail may not be configured.",
                config.mail_directory.display()
            );
        }
        if !db_path.exists() {
            tracing::warn!(
                "Envelope Index not found at: {}. Trying to continue...",
                db_path.display()
            );
        }
        validate_config(&config)?;
        let index = Arc::new(MailIndex::new(&db_path)?);
        Ok(Self {
            config: Arc::new(config),
            index,
            registry: Arc::new(CacheRegistry::new()),
            limits: Arc::default(),
        })
    }

    /// Convert a JSON Value to Arc<Map<String, Value>> for Tool schema.
    fn value_to_schema(value: Value) -> Arc<Map<String, Value>> {
        match value {
            Value::Object(map) => Arc::new(map),
            _ => Arc::new(Map::new()),
        }
    }

    /// Build an MCP input schema directly from the typed params struct.
    fn tool_schema<T: JsonSchema>() -> Arc<Map<String, Value>> {
        Self::value_to_schema(
            serde_json::to_value(schemars::schema_for!(T)).unwrap_or(Value::Object(Map::new())),
        )
    }

    /// Create a read-only tool definition with typed input and output schemas.
    fn read_only_tool<TParams, TResponse>(name: &'static str, description: &'static str) -> Tool
    where
        TParams: JsonSchema,
        TResponse: JsonSchema + 'static,
    {
        Tool::new(name, description, Self::tool_schema::<TParams>())
            .with_annotations(ToolAnnotations::new().read_only(true))
            .with_output_schema::<TResponse>()
    }

    /// Format an elapsed duration as fractional seconds with millisecond precision.
    fn format_elapsed_seconds(elapsed: Duration) -> String {
        format!("{:.3}", elapsed.as_secs_f64())
    }

    /// Emit a warn-level completion log for a tool invocation.
    fn log_tool_completion(name: &str, elapsed: Duration, outcome: &str) {
        tracing::warn!(
            "tool completed: name={}, outcome={}, elapsed_s={}",
            name,
            outcome,
            Self::format_elapsed_seconds(elapsed)
        );
    }

    fn call_typed_tool<P: DeserializeOwned, R: Serialize>(
        arguments: Map<String, Value>,
        run: impl FnOnce(P) -> Result<R, MailMcpError>,
    ) -> Result<CallToolResult, McpError> {
        let response = match serde_json::from_value(Value::Object(arguments))
            .map_err(|error| MailMcpError::Validation(format!("Invalid parameters: {error}")))
            .and_then(run)
        {
            Ok(value) => value,
            Err(
                error @ (MailMcpError::Validation(_)
                | MailMcpError::MessageNotFound { .. }
                | MailMcpError::AttachmentNotFound { .. }),
            ) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    error.to_string(),
                )]));
            }
            Err(error) => return Err(error.into()),
        };
        let value = serde_json::to_value(response).map_err(|e| {
            McpError::internal_error(
                "failed to serialize response",
                Some(json!({ "reason": e.to_string() })),
            )
        })?;
        Ok(CallToolResult::structured(value))
    }

    /// List all available tools.
    #[must_use]
    pub fn tool_definitions() -> Vec<Tool> {
        vec![
            Self::read_only_tool::<SearchMessagesInput, SearchMessagesOutput>(
                "search_messages",
                "Search Apple Mail metadata (id, subject, from, date, mailbox). Use to find \
                 message_id values; use list_accounts first to discover accounts/mailboxes, or \
                 get_message if message_id is known. Requires at least one filter \
                 (subject_match and include_total alone are not filters).",
            ),
            Self::read_only_tool::<ListAccountsParams, ListAccountsResponse>(
                "list_accounts",
                "Discover mail accounts and optional mailbox lists (include_mailboxes=true). \
                 Call first before passing account or mailbox filters to search_messages.",
            ),
            Self::read_only_tool::<GetMessageParams, GetMessageResponse>(
                "get_message",
                "Read one message's metadata, bounded body window, and attachment list by \
                 message_id. Use search_messages first if message_id is unknown; use \
                 get_attachment_content for attachment text.",
            ),
            Self::read_only_tool::<GetAttachmentParams, GetAttachmentResponse>(
                "get_attachment_content",
                "Extract text from an attachment as a bounded content window. \
                 Call get_message first to obtain message_id and attachment_id.",
            ),
        ]
    }

    /// Call a tool by name with the given arguments.
    async fn call_tool_by_name(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<CallToolResult, McpError> {
        let permit = self.limits.acquire(Instant::now())?;
        let index = Arc::clone(&self.index);
        let config = Arc::clone(&self.config);
        let registry = Arc::clone(&self.registry);
        let name = name.to_owned();
        tokio::task::spawn_blocking(move || {
            // A cancelled request must occupy its slot until the blocking work finishes.
            let _permit = permit;
            let locator = EmlxLocator::new(&registry);
            match name.as_str() {
                "search_messages" => Self::call_typed_tool(arguments, |p| {
                    index.with_reader(|repo| tool_search_messages(&config, repo, &locator, p))
                }),
                "get_message" => Self::call_typed_tool(arguments, |p| {
                    index.with_reader(|repo| tool_get_message(&config, repo, &locator, p))
                }),
                "get_attachment_content" => Self::call_typed_tool(arguments, |p| {
                    index.with_reader(|repo| tool_get_attachment(&config, repo, &locator, p))
                }),
                "list_accounts" => Self::call_typed_tool(arguments, |p| {
                    index.with_reader(|repo| tool_list_accounts(&config, repo, p))
                }),
                _ => Err(McpError::invalid_request("Unknown tool method", None)),
            }
        })
        .await
        .map_err(|_| McpError::internal_error("Mail worker failed", None))?
    }
}

impl ServerHandler for MailMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "apple-mail-mcp",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Read-only Apple Mail access. Workflow: list_accounts → search_messages → \
                 get_message → get_attachment_content. Skip search_messages if message_id is \
                 already known. Scope = startup account allowlist; Filter = per-call \
                 search_messages constraint. Search pages use next_offset while has_more is true. \
                 Keep the same filters. Mail sync can change results between pages. Request \
                 include_total for an exact row count on that call. Bodies and attachments arrive in bounded windows: \
                 pass window.next_offset and window.source_revision to continue, or restart \
                 at offset 0 on revision mismatch. Partial and not_found responses include \
                 guidance for the next step. A complete window can still have extraction_limitations.",
            )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let tools = Self::tool_definitions();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name;
        let args = request.arguments.unwrap_or_default();
        let started = Instant::now();
        let result = self.call_tool_by_name(&name, args).await;
        let outcome = match &result {
            Ok(r) if r.is_error != Some(true) => "success",
            Ok(_) => "tool_error",
            Err(_) => "error",
        };

        let logged_name = match name.as_ref() {
            "search_messages" | "list_accounts" | "get_message" | "get_attachment_content" => {
                name.as_ref()
            }
            _ => "unknown",
        };
        Self::log_tool_completion(logged_name, started.elapsed(), outcome);

        result.map(CallToolResponse::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io;
    use std::io::Write;
    use std::sync::Mutex;
    use std::time::Duration;
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone, Default)]
    struct SharedWriter {
        buffer: Arc<Mutex<Vec<u8>>>,
    }

    struct SharedWriterGuard {
        buffer: Arc<Mutex<Vec<u8>>>,
    }

    impl<'a> MakeWriter<'a> for SharedWriter {
        type Writer = SharedWriterGuard;

        fn make_writer(&'a self) -> Self::Writer {
            SharedWriterGuard {
                buffer: Arc::clone(&self.buffer),
            }
        }
    }

    impl Write for SharedWriterGuard {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.buffer
                .lock()
                .expect("buffer lock")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn format_elapsed_seconds_formats_fractional_seconds() {
        assert_eq!(
            MailMcpServer::format_elapsed_seconds(Duration::from_millis(1250)),
            "1.250"
        );
    }

    #[test]
    fn log_tool_completion_emits_warn_log_with_elapsed_seconds() {
        let writer = SharedWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_writer(writer.clone())
            .finish();
        let dispatch = tracing::Dispatch::new(subscriber);

        tracing::dispatcher::with_default(&dispatch, || {
            MailMcpServer::log_tool_completion(
                "search_messages",
                Duration::from_millis(1250),
                "success",
            );
        });

        let output = String::from_utf8(writer.buffer.lock().expect("buffer lock").clone())
            .expect("utf8 log output");
        assert!(
            output
                .contains("tool completed: name=search_messages, outcome=success, elapsed_s=1.250"),
            "unexpected log output: {output}"
        );
    }

    #[test]
    fn value_to_schema_with_object() {
        let value = json!({"type": "object", "properties": {}});
        let result = MailMcpServer::value_to_schema(value);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn value_to_schema_with_non_object() {
        let value = json!("not an object");
        let result = MailMcpServer::value_to_schema(value);
        assert_eq!(result.len(), 0);
    }

    fn create_temp_config() -> (tempfile::TempDir, MailConfig) {
        let temp_dir = tempfile::TempDir::new().expect("temp dir");
        let mail_directory = temp_dir.path().to_path_buf();
        let mail_version = "V10".to_string();
        let db_dir = mail_directory.join(&mail_version).join("MailData");
        std::fs::create_dir_all(&db_dir).expect("mail data dir");
        let db_path = db_dir.join("Envelope Index");
        // Create a real SQLite database instead of a placeholder file
        let conn = rusqlite::Connection::open(&db_path).expect("create db");
        conn.execute_batch(
            r#"
            CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
            CREATE TABLE messages (
                ROWID INTEGER PRIMARY KEY,
                mailbox INTEGER,
                date_sent INTEGER,
                date_received INTEGER,
                message_id TEXT,
                global_message_id INTEGER,
                subject INTEGER,
                sender INTEGER
            );
            "#,
        )
        .expect("create schema");
        drop(conn);

        let config = MailConfig::new(mail_directory, mail_version, None, HashMap::new(), None)
            .expect("config");
        (temp_dir, config)
    }

    #[tokio::test]
    async fn idle_mcp_session_never_pins_the_wal() {
        let (_home, config) = create_temp_config();
        let writer = rusqlite::Connection::open(config.envelope_db_path()).expect("writer");
        writer.busy_timeout(Duration::ZERO).expect("no wait");
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL; INSERT INTO mailboxes VALUES(1,'imap://test/Inbox')",
            )
            .expect("seed WAL");
        let server = MailMcpServer::new(config).expect("reader");
        for count in 1..=2 {
            writer
                .execute("INSERT INTO messages(mailbox) VALUES(1)", [])
                .expect("commit");
            let result = server
                .call_tool_by_name("list_accounts", Map::new())
                .await
                .expect("inventory");
            let response = serde_json::to_value(result).expect("tool result");
            assert_ne!(response["isError"], true);
            assert_eq!(
                response["structuredContent"]["accounts"][0]["message_count"],
                count
            );
            writer
                .execute_batch("PRAGMA journal_mode=DELETE")
                .expect("idle session released WAL");
            writer
                .execute_batch("PRAGMA journal_mode=WAL")
                .expect("wal");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mcp_requires_a_fresh_session_after_index_replacement() {
        let (_home, config) = create_temp_config();
        let db_path = config.envelope_db_path();
        let (_replacement, other) = create_temp_config();
        let server = MailMcpServer::new(config).expect("reader");
        std::fs::rename(other.envelope_db_path(), &db_path).expect("replace");
        let error = server
            .call_tool_by_name("list_accounts", Map::new())
            .await
            .expect_err("replaced index");
        assert!(error.message.contains("replaced"), "{error}");
    }

    #[test]
    fn get_info_returns_server_info() {
        let (_temp_dir, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server creation");
        let info = server.get_info();
        assert_eq!(info.server_info.name, "apple-mail-mcp");
    }

    #[test]
    fn list_tools_returns_tool_definitions() {
        let tools = MailMcpServer::tool_definitions();
        assert!(!tools.is_empty());
        // Should have at least search_messages, get_message, get_attachment_content, list_accounts
        assert!(tools.len() >= 4);
    }

    #[test]
    fn tool_descriptions_are_concise() {
        let tools = MailMcpServer::tool_definitions();
        for tool in &tools {
            let desc = tool.description.as_deref().unwrap_or("");
            assert!(
                desc.len() <= 320,
                "Tool '{}' description is {} bytes (max 320): {}",
                tool.name,
                desc.len(),
                desc
            );
        }
    }

    #[test]
    fn server_info_instructions_within_budget() {
        let (_temp_dir, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server creation");
        let info = server.get_info();
        let json = serde_json::to_value(&info).expect("serialize server info");
        let instructions = json["instructions"].as_str().expect("instructions string");
        assert!(
            instructions.len() <= 900,
            "ServerInfo instructions is {} bytes (max 900): {}",
            instructions.len(),
            instructions
        );
    }

    #[test]
    fn all_tools_have_output_schema() {
        let tools = MailMcpServer::tool_definitions();
        for tool in &tools {
            assert!(
                tool.output_schema.is_some(),
                "Tool '{}' should have outputSchema",
                tool.name
            );
        }
    }

    #[test]
    fn mcp_surface_follows_progressive_disclosure_and_documents_every_arg() {
        let (_temp_dir, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server creation");
        let info = server.get_info();
        let info_json = serde_json::to_value(&info).expect("serialize server info");
        let instructions = info_json["instructions"]
            .as_str()
            .expect("instructions string");

        assert!(
            !instructions.contains("--scope-account") && !instructions.contains("search --account"),
            "MCP server instructions should not leak CLI flags: {instructions}"
        );

        let tools = MailMcpServer::tool_definitions();
        for tool in &tools {
            let schema = serde_json::to_value(tool).expect("serialize tool");
            let properties = schema["inputSchema"]["properties"]
                .as_object()
                .expect("inputSchema properties");
            for (arg_name, arg_schema) in properties {
                let desc = arg_schema["description"].as_str().unwrap_or("");
                assert!(
                    !desc.is_empty(),
                    "Tool '{}' argument '{}' must have a schema description",
                    tool.name,
                    arg_name
                );
            }
        }
    }

    #[tokio::test]
    async fn call_tool_by_name_unknown_tool() {
        let (_temp_dir, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server creation");

        let result = server.call_tool_by_name("unknown_tool", Map::new()).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn call_tool_by_name_list_accounts() {
        let (_temp_dir, config) = create_temp_config();

        // Create test database with mailboxes using proper SQLite API
        let db_path = config.envelope_db_path();
        // Remove the placeholder file first
        let _ = std::fs::remove_file(&db_path);
        let conn = rusqlite::Connection::open(&db_path).expect("create db");
        conn.execute_batch(
            r#"
            CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
            CREATE TABLE messages (ROWID INTEGER PRIMARY KEY, mailbox INTEGER, date_sent INTEGER, date_received INTEGER, message_id TEXT, global_message_id INTEGER, subject INTEGER, sender INTEGER);
            INSERT INTO mailboxes VALUES (1, 'imap://test/INBOX');
            INSERT INTO messages VALUES (1, 1, 0, 0, 'msg1', NULL, NULL, NULL);
            "#,
        ).expect("seed db");
        drop(conn);

        let server = MailMcpServer::new(config).expect("server creation");

        let result = server.call_tool_by_name("list_accounts", Map::new()).await;

        assert!(result.is_ok());
        let call_result = result.unwrap();
        assert!(!call_result.content.is_empty());
    }

    #[test]
    fn shared_budget_releases_workers_and_expires_old_calls() {
        let limits = CallLimits::default();
        let now = Instant::now();
        let busy: [_; MAX_WORKERS] = std::array::from_fn(|_| limits.acquire(now).unwrap());
        assert!(limits.acquire(now).is_err());
        drop(busy);
        for _ in MAX_WORKERS..MAX_CALLS_PER_SECOND {
            drop(limits.acquire(now).unwrap());
        }
        assert!(limits.acquire(now).is_err());
        assert!(limits.acquire(now + Duration::from_secs(1)).is_ok());
    }

    fn assert_tool_error(result: Result<CallToolResult, McpError>, expected: &str) {
        let wire = serde_json::to_value(result.expect("tool-level result")).expect("serialize");
        assert_eq!(wire["isError"], true, "{wire}");
        assert!(wire.get("structuredContent").is_none());
        assert!(
            wire["content"][0]["text"]
                .as_str()
                .is_some_and(|s| s.contains(expected)),
            "{wire}"
        );
    }

    #[tokio::test]
    async fn query_failure_stays_a_protocol_error() {
        let (_home, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server");
        let args = Map::from_iter([("subject_query".to_owned(), json!("Q3"))]);
        let error = server
            .call_tool_by_name("search_messages", args)
            .await
            .expect_err("schema missing");
        assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
    }

    #[tokio::test]
    async fn call_tool_by_name_search_messages_requires_filter() {
        let (_temp_dir, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server creation");

        let mut args = Map::new();
        args.insert("limit".to_string(), json!(20));

        assert_tool_error(
            server.call_tool_by_name("search_messages", args).await,
            "At least one filter",
        );
    }

    #[tokio::test]
    async fn call_tool_by_name_search_messages_rejects_zero_limit() {
        let (_temp_dir, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server creation");

        let mut args = Map::new();
        args.insert("subject_query".to_string(), json!("Q3"));
        args.insert("limit".to_string(), json!(0));

        assert_tool_error(
            server.call_tool_by_name("search_messages", args).await,
            "limit must be between 1 and 100",
        );
    }

    #[tokio::test]
    async fn call_tool_by_name_search_messages_rejects_unknown_fields() {
        let (_temp_dir, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server creation");

        let mut args = Map::new();
        args.insert("subject_query".to_string(), json!("Q3"));
        args.insert("subject_mtcch".to_string(), json!("literal"));

        assert_tool_error(
            server.call_tool_by_name("search_messages", args).await,
            "unknown field",
        );
    }

    #[tokio::test]
    async fn call_tool_by_name_search_messages_rejects_unknown_subject_match() {
        let (_temp_dir, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server creation");

        let mut args = Map::new();
        args.insert("subject_query".to_string(), json!("Q3"));
        args.insert("subject_match".to_string(), json!("fuzzy"));

        assert_tool_error(
            server.call_tool_by_name("search_messages", args).await,
            "fuzzy",
        );
    }

    #[tokio::test]
    async fn call_tool_by_name_search_messages_rejects_literal_without_a_subject() {
        let (_temp_dir, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server creation");

        let mut args = Map::new();
        args.insert("sender".to_string(), json!("alice@example.com"));
        args.insert("subject_match".to_string(), json!("literal"));

        assert_tool_error(
            server.call_tool_by_name("search_messages", args).await,
            "literal",
        );
    }

    #[test]
    fn search_schema_advertises_the_subject_match_modes() {
        let tools = MailMcpServer::tool_definitions();
        let search_messages = tools
            .iter()
            .find(|tool| tool.name == "search_messages")
            .expect("search_messages tool");
        let schema = serde_json::to_value(search_messages).expect("serialize tool");

        assert_eq!(schema["inputSchema"]["additionalProperties"], json!(false));

        let modes = schema["inputSchema"]["$defs"]["SubjectMatch"]["oneOf"]
            .as_array()
            .expect("SubjectMatch is published as a oneOf of constants");
        let published = modes
            .iter()
            .filter_map(|variant| variant["const"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            published,
            ["tokens", "literal"],
            "the schema must publish both match modes: {schema}"
        );
    }

    #[test]
    fn search_schema_advertises_the_optional_total() {
        let tools = MailMcpServer::tool_definitions();
        let search_messages = tools
            .iter()
            .find(|tool| tool.name == "search_messages")
            .expect("search_messages tool");
        let schema = serde_json::to_value(search_messages).expect("serialize tool");

        assert_eq!(
            schema["inputSchema"]["properties"]["include_total"]["type"],
            json!("boolean"),
            "the input schema must publish include_total: {schema}"
        );
        assert!(
            schema["outputSchema"]["properties"]
                .get("total_matches")
                .is_some(),
            "the output schema must publish total_matches: {schema}"
        );
    }

    /// Build a config whose index holds a counted Corpus: three rows in one
    /// account and one in another, all matching `Count Marker`.
    fn create_counted_config() -> (tempfile::TempDir, MailConfig) {
        let temp_dir = tempfile::TempDir::new().expect("temp dir");
        let mail_directory = temp_dir.path().to_path_buf();
        let mail_version = "V10".to_string();
        let db_dir = mail_directory.join(&mail_version).join("MailData");
        std::fs::create_dir_all(&db_dir).expect("mail data dir");
        let db_path = db_dir.join("Envelope Index");
        let conn = rusqlite::Connection::open(&db_path).expect("create db");
        conn.execute_batch(
            r#"
            CREATE TABLE subjects (ROWID INTEGER PRIMARY KEY, subject TEXT);
            CREATE TABLE addresses (ROWID INTEGER PRIMARY KEY, address TEXT);
            CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
            CREATE TABLE summaries (ROWID INTEGER PRIMARY KEY, summary TEXT);
            CREATE TABLE attachments (ROWID INTEGER PRIMARY KEY, message INTEGER, attachment_id TEXT, name TEXT);
            CREATE TABLE messages (
                ROWID INTEGER PRIMARY KEY,
                subject INTEGER,
                sender INTEGER,
                mailbox INTEGER,
                summary INTEGER,
                date_sent INTEGER,
                date_received INTEGER,
                message_id TEXT,
                global_message_id INTEGER
            );
            CREATE TABLE message_global_data (ROWID INTEGER PRIMARY KEY, message_id INTEGER, message_id_header TEXT);
            INSERT INTO mailboxes VALUES (1, 'imap://account-a/INBOX'), (2, 'ews://account-b/Inbox');
            INSERT INTO subjects VALUES (301, 'Count Marker'), (302, 'Count Marker'),
                (303, 'Count Marker'), (304, 'Count Marker');
            INSERT INTO message_global_data VALUES (301, 301, '<dup@mail>'),
                (302, 302, '<dup@mail>'), (303, 303, '<third@mail>'), (304, 304, '<outside@mail>');
            INSERT INTO messages VALUES (301, 301, NULL, 1, NULL, 700000000, 700000000, '<dup@mail>', 301);
            INSERT INTO messages VALUES (302, 302, NULL, 1, NULL, 700000001, 700000001, '<dup@mail>', 302);
            INSERT INTO messages VALUES (303, 303, NULL, 1, NULL, 700000002, 700000002, '<third@mail>', 303);
            INSERT INTO messages VALUES (304, 304, NULL, 2, NULL, 700000003, 700000003, '<outside@mail>', 304);
            "#,
        )
        .expect("seed counted schema");
        drop(conn);

        let config = MailConfig::new(mail_directory, mail_version, None, HashMap::new(), None)
            .expect("config");
        (temp_dir, config)
    }

    #[tokio::test]
    async fn call_tool_by_name_search_messages_returns_the_requested_total() {
        let (_temp_dir, config) = create_counted_config();
        let server = MailMcpServer::new(config).expect("server creation");

        let mut args = Map::new();
        args.insert("subject_query".to_string(), json!("Count Marker"));
        args.insert("limit".to_string(), json!(2));
        args.insert("include_total".to_string(), json!(true));

        let result = server
            .call_tool_by_name("search_messages", args)
            .await
            .expect("counted search");
        let value = result.structured_content.expect("structured content");

        assert_eq!(
            value["total_matches"],
            json!(4),
            "the count spans the Corpus, not the Page: {value}"
        );
        assert_eq!(value["messages"].as_array().expect("messages").len(), 2);
        assert_eq!(value["has_more"], json!(true));

        // The same request without the flag omits the field.
        let mut args = Map::new();
        args.insert("subject_query".to_string(), json!("Count Marker"));
        args.insert("limit".to_string(), json!(2));
        let result = server
            .call_tool_by_name("search_messages", args)
            .await
            .expect("ordinary search");
        let value = result.structured_content.expect("structured content");
        assert!(
            value.get("total_matches").is_none(),
            "an ordinary request must not carry a count: {value}"
        );

        // A requested count is present as zero when nothing matches.
        let mut args = Map::new();
        args.insert("subject_query".to_string(), json!("No Such Subject"));
        args.insert("include_total".to_string(), json!(true));
        let result = server
            .call_tool_by_name("search_messages", args)
            .await
            .expect("empty counted search");
        let value = result.structured_content.expect("structured content");
        assert_eq!(value["outcome"], json!("not_found"));
        assert_eq!(value["total_matches"], json!(0));

        // An offset past the end keeps the positive Corpus count.
        let mut args = Map::new();
        args.insert("subject_query".to_string(), json!("Count Marker"));
        args.insert("limit".to_string(), json!(2));
        args.insert("offset".to_string(), json!(4));
        args.insert("include_total".to_string(), json!(true));
        let result = server
            .call_tool_by_name("search_messages", args)
            .await
            .expect("counted continuation");
        let value = result.structured_content.expect("structured content");
        assert_eq!(value["outcome"], json!("not_found"));
        assert_eq!(value["total_matches"], json!(4));
        assert_eq!(value["has_more"], json!(false));
        assert!(
            value["guidance"]
                .as_str()
                .is_some_and(|guidance| guidance.contains("offset")),
            "the guidance must name the offset: {value}"
        );
    }

    #[tokio::test]
    async fn call_tool_by_name_search_messages_rejects_total_without_a_filter() {
        let (_temp_dir, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server creation");

        let mut args = Map::new();
        args.insert("include_total".to_string(), json!(true));

        assert_tool_error(
            server.call_tool_by_name("search_messages", args).await,
            "At least one filter",
        );
    }

    /// Build a fixture whose index holds one in-Scope message, optionally also
    /// holding an address that is only reachable outside that Scope.
    fn create_scoped_index_config(out_of_scope_address: bool) -> (tempfile::TempDir, MailConfig) {
        let temp_dir = tempfile::TempDir::new().expect("temp dir");
        let mail_directory = temp_dir.path().to_path_buf();
        let mail_version = "V10".to_string();
        let db_dir = mail_directory.join(&mail_version).join("MailData");
        std::fs::create_dir_all(&db_dir).expect("mail data dir");
        let db_path = db_dir.join("Envelope Index");
        let conn = rusqlite::Connection::open(&db_path).expect("create db");
        conn.execute_batch(
            r#"
            CREATE TABLE subjects (ROWID INTEGER PRIMARY KEY, subject TEXT);
            CREATE TABLE addresses (ROWID INTEGER PRIMARY KEY, address TEXT);
            CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
            CREATE TABLE message_global_data (ROWID INTEGER PRIMARY KEY, message_id INTEGER, message_id_header TEXT);
            CREATE TABLE messages (
                ROWID INTEGER PRIMARY KEY,
                subject INTEGER,
                sender INTEGER,
                mailbox INTEGER,
                summary INTEGER,
                date_sent INTEGER,
                date_received INTEGER,
                message_id TEXT,
                global_message_id INTEGER
            );
            INSERT INTO subjects VALUES (1, 'Q3 Review');
            INSERT INTO addresses VALUES (1, 'alice@example.com');
            INSERT INTO mailboxes VALUES (1, 'imap://account-a/INBOX');
            INSERT INTO messages VALUES (1, 1, 1, 1, NULL, 748051200, 748051200, '<msg1@mail>', NULL);
            "#,
        )
        .expect("seed db");
        if out_of_scope_address {
            conn.execute(
                "INSERT INTO addresses (ROWID, address) VALUES (2, 'carol@example.com')",
                [],
            )
            .expect("seed out-of-scope address");
        }
        drop(conn);

        let config = MailConfig::new(
            mail_directory,
            mail_version,
            Some(vec!["imap://account-a".to_string()]),
            HashMap::new(),
            None,
        )
        .expect("scoped config");
        (temp_dir, config)
    }

    /// Run a sender search for an address that no in-Scope message uses and
    /// return the outcome and guidance of the resulting empty first Page.
    async fn empty_page_outcome_and_guidance(out_of_scope_address: bool) -> (String, String) {
        let (_temp, config) = create_scoped_index_config(out_of_scope_address);
        let server = MailMcpServer::new(config).expect("server creation");

        let mut args = Map::new();
        args.insert("sender".to_string(), json!("carol@example.com"));

        let result = server
            .call_tool_by_name("search_messages", args)
            .await
            .expect("an empty Page is a successful outcome");
        let payload = result.structured_content.expect("structured payload");

        let outcome = payload["outcome"].as_str().expect("outcome").to_string();
        let guidance = payload["guidance"].as_str().expect("guidance").to_string();
        (outcome, guidance)
    }

    #[tokio::test]
    async fn search_when_empty_first_page_then_guidance_is_identical_across_scope_fixtures() {
        // The two indexes differ only by an address reachable outside the
        // Scope, so the scoped outcome is the same and so must be the guidance.
        let (outcome_without, guidance_without) = empty_page_outcome_and_guidance(false).await;
        let (outcome_with, guidance_with) = empty_page_outcome_and_guidance(true).await;

        assert_eq!(outcome_without, "not_found");
        assert_eq!(outcome_with, "not_found");
        assert_eq!(
            guidance_without, guidance_with,
            "guidance must derive from the scoped outcome, not from an index-wide address probe"
        );
    }

    #[test]
    fn tool_definitions_all_read_only() {
        let tools = MailMcpServer::tool_definitions();
        assert_eq!(tools.len(), 4);

        for tool in &tools {
            assert!(
                tool.annotations.as_ref().and_then(|a| a.read_only_hint) == Some(true),
                "Tool {} should be read-only",
                tool.name
            );
        }
    }

    #[test]
    fn tool_definitions_expose_typed_input_schema_constraints() {
        let tools = MailMcpServer::tool_definitions();

        let search_messages = tools
            .iter()
            .find(|tool| tool.name == "search_messages")
            .expect("search_messages tool");
        let search_schema = serde_json::to_value(search_messages).expect("serialize tool");
        assert_eq!(
            search_schema["inputSchema"]["additionalProperties"],
            json!(false)
        );

        let limit = &search_schema["inputSchema"]["properties"]["limit"];
        assert_eq!(limit["minimum"], 1);
        assert_eq!(limit["maximum"], 100);
        assert_eq!(limit["default"], 20);

        let get_message = tools
            .iter()
            .find(|tool| tool.name == "get_message")
            .expect("get_message tool");
        let get_message_schema = serde_json::to_value(get_message).expect("serialize tool");
        assert_eq!(
            get_message_schema["inputSchema"]["required"],
            json!(["message_id"])
        );

        let get_attachment = tools
            .iter()
            .find(|tool| tool.name == "get_attachment_content")
            .expect("get_attachment_content tool");
        let get_attachment_schema = serde_json::to_value(get_attachment).expect("serialize tool");
        assert_eq!(
            get_attachment_schema["inputSchema"]["required"],
            json!(["attachment_id", "message_id"])
        );
    }

    #[tokio::test]
    async fn call_tool_with_invalid_params() {
        let (_temp_dir, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server creation");

        // Pass invalid JSON for search_messages params
        let mut args = Map::new();
        args.insert("limit".to_string(), json!("not_a_number"));

        assert_tool_error(
            server.call_tool_by_name("search_messages", args).await,
            "invalid type",
        );
    }

    #[test]
    fn format_elapsed_seconds_formats_correctly() {
        assert_eq!(
            MailMcpServer::format_elapsed_seconds(Duration::from_millis(0)),
            "0.000"
        );
        assert_eq!(
            MailMcpServer::format_elapsed_seconds(Duration::from_millis(1)),
            "0.001"
        );
        assert_eq!(
            MailMcpServer::format_elapsed_seconds(Duration::from_millis(100)),
            "0.100"
        );
        assert_eq!(
            MailMcpServer::format_elapsed_seconds(Duration::from_millis(1234)),
            "1.234"
        );
        assert_eq!(
            MailMcpServer::format_elapsed_seconds(Duration::from_secs(10)),
            "10.000"
        );
    }

    #[test]
    fn log_tool_completion_emits_log() {
        // Just ensure the function can be called without panicking
        MailMcpServer::log_tool_completion("test_tool", Duration::from_millis(100), "success");
    }

    #[test]
    fn value_to_schema_with_object_additional() {
        let obj = json!({"key": "value"});
        let schema = MailMcpServer::value_to_schema(obj);
        assert!(!schema.is_empty());
        assert!(schema.contains_key("key"));
    }

    #[test]
    fn value_to_schema_with_non_object_additional() {
        let non_obj = json!("string");
        let schema = MailMcpServer::value_to_schema(non_obj);
        assert!(schema.is_empty());

        let non_obj2 = json!(123);
        let schema2 = MailMcpServer::value_to_schema(non_obj2);
        assert!(schema2.is_empty());

        let non_obj3 = json!(null);
        let schema3 = MailMcpServer::value_to_schema(non_obj3);
        assert!(schema3.is_empty());
    }

    #[test]
    fn server_new_with_invalid_config() {
        // Create invalid config (empty mail version)
        let config = MailConfig::new("/nonexistent".into(), "".into(), None, HashMap::new(), None);
        assert!(config.is_err());
    }

    #[tokio::test]
    async fn call_tool_by_name_get_message_requires_message_id() {
        let (_temp_dir, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server creation");

        // Call get_message without message_id
        let args = Map::new();

        assert_tool_error(
            server.call_tool_by_name("get_message", args).await,
            "message_id",
        );
    }

    #[tokio::test]
    async fn call_tool_by_name_get_attachment_requires_attachment_id() {
        let (_temp_dir, config) = create_temp_config();
        let server = MailMcpServer::new(config).expect("server creation");

        // Call get_attachment_content without attachment_id
        let args = Map::new();

        assert_tool_error(
            server
                .call_tool_by_name("get_attachment_content", args)
                .await,
            "attachment_id",
        );
    }
}
