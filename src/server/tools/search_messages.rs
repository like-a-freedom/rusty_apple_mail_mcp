//! `search_messages` tool implementation.

use std::sync::Arc;

use crate::db::{
    MailRepository, MessagePage, MessageRow, SearchParams, SubjectCriterion, SubjectMatch,
};
use crate::error::MailMcpError;
use crate::mail::EmlxLocator;
use crate::mail::parser::{Payloads, read_revision};
use crate::server::tools::ResponseOutcome;
use crate::{MailConfig, MessageMeta};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Parameters for the `search_messages` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchMessagesParams {
    /// Text to search in subject (partial match, case-insensitive)
    pub subject_query: Option<String>,
    /// Start of date range (YYYY-MM-DD, inclusive)
    pub date_from: Option<String>,
    /// End of date range (YYYY-MM-DD, inclusive)
    pub date_to: Option<String>,
    /// Sender email address (exact match)
    pub sender: Option<String>,
    /// Recipient participant email address (To/CC exact match)
    pub participant: Option<String>,
    /// Account identifier returned by `list_accounts` (for example, `ews://account-id`)
    pub account: Option<String>,
    /// Substring match against the mailbox URL path (subfolders included automatically;
    /// percent-encode spaces or Unicode if stored encoded, e.g. `Sent%20Items`)
    pub mailbox: Option<String>,
    /// Maximum number of results (default 20, min 1, max 100)
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: u32,
    /// Offset for pagination (use `next_offset` from previous response)
    #[serde(default)]
    pub offset: u32,
    /// Include ~200 character body preview
    #[serde(default)]
    pub include_body_preview: bool,
}

fn default_limit() -> u32 {
    20
}

impl From<SearchMessagesParams> for SearchParams {
    fn from(p: SearchMessagesParams) -> Self {
        Self {
            subject_query: p.subject_query,
            date_from: None,
            date_to: None,
            sender: p.sender,
            participant: p.participant,
            account: p.account,
            allowed_accounts: None,
            mailbox: p.mailbox,
            limit: p.limit,
            offset: p.offset,
        }
    }
}

// The filters mirror `SearchMessagesParams`, which keeps its field list for
// source compatibility, so this type repeats them and adds the match mode the
// request carries. The two field lists must stay in step.
//
// The doc comment is published as the schema description, so it stays short.
/// Input for the `search_messages` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchMessagesInput {
    /// Text to search in subject (partial match, case-insensitive; the exact
    /// text when `subject_match` is `literal`)
    pub subject_query: Option<String>,
    /// Start of date range (YYYY-MM-DD, inclusive)
    pub date_from: Option<String>,
    /// End of date range (YYYY-MM-DD, inclusive)
    pub date_to: Option<String>,
    /// Sender email address (exact match)
    pub sender: Option<String>,
    /// Recipient participant email address (To/CC exact match)
    pub participant: Option<String>,
    /// Account identifier returned by `list_accounts` (for example, `ews://account-id`)
    pub account: Option<String>,
    /// Substring match against the mailbox URL path (subfolders included automatically;
    /// percent-encode spaces or Unicode if stored encoded, e.g. `Sent%20Items`)
    pub mailbox: Option<String>,
    /// Maximum number of results (default 20, min 1, max 100)
    #[serde(default = "default_limit")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: u32,
    /// Offset for pagination (use `next_offset` from previous response)
    #[serde(default)]
    pub offset: u32,
    /// Include ~200 character body preview
    #[serde(default)]
    pub include_body_preview: bool,
    /// Request the exact matching-row count for these Filters (default false)
    #[serde(default)]
    pub include_total: bool,
    /// How `subject_query` is matched: `tokens` (default) or `literal`
    #[serde(default)]
    pub subject_match: SubjectMatch,
}

impl From<SearchMessagesParams> for SearchMessagesInput {
    fn from(p: SearchMessagesParams) -> Self {
        Self {
            subject_query: p.subject_query,
            date_from: p.date_from,
            date_to: p.date_to,
            sender: p.sender,
            participant: p.participant,
            account: p.account,
            mailbox: p.mailbox,
            limit: p.limit,
            offset: p.offset,
            include_body_preview: p.include_body_preview,
            include_total: false,
            subject_match: SubjectMatch::Tokens,
        }
    }
}

/// Response message item for `search_messages` results.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SearchMessageResult {
    pub id: String,
    pub subject: String,
    pub from: String,
    pub date_sent: Option<String>,
    pub mailbox: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub attachment_count: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_preview: Option<String>,
}

const fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// Response for `search_messages` tool.
///
/// The legacy public shape without the optional count. The running tool
/// produces [`SearchMessagesOutput`] and converts to this type for callers that
/// do not request a count.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SearchMessagesResponse {
    pub outcome: ResponseOutcome,
    pub messages: Vec<SearchMessageResult>,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
}

impl SearchMessagesResponse {
    /// Create a not-found response with a guidance message.
    pub fn not_found(guidance: impl Into<String>) -> Self {
        Self {
            outcome: ResponseOutcome::NotFound,
            guidance: Some(guidance.into()),
            messages: Vec::new(),
            has_more: false,
            next_offset: None,
        }
    }

    /// Create a partial response with a result and guidance.
    pub fn partial(messages: Vec<SearchMessageResult>, guidance: impl Into<String>) -> Self {
        let has_more = messages.len() >= 100;
        Self {
            outcome: ResponseOutcome::Partial,
            has_more,
            next_offset: None,
            guidance: Some(guidance.into()),
            messages,
        }
    }

    /// Create a success response with messages.
    pub fn success(
        messages: Vec<SearchMessageResult>,
        has_more: bool,
        next_offset: Option<u32>,
    ) -> Self {
        Self {
            outcome: ResponseOutcome::Success,
            has_more,
            next_offset,
            guidance: None,
            messages,
        }
    }
}

/// Wire response for `search_messages`, including the optional exact count.
///
/// This is the MCP and CLI response shape. [`SearchMessagesResponse`] remains
/// the public Rust response without the count, so callers that construct it
/// keep compiling.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SearchMessagesOutput {
    pub outcome: ResponseOutcome,
    pub messages: Vec<SearchMessageResult>,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_matches: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
}

impl SearchMessagesOutput {
    /// Build a not-found response, preserving a requested count.
    fn not_found(guidance: impl Into<String>, total_matches: Option<u64>) -> Self {
        Self {
            outcome: ResponseOutcome::NotFound,
            messages: Vec::new(),
            has_more: false,
            next_offset: None,
            total_matches,
            guidance: Some(guidance.into()),
        }
    }

    /// Build a success response, preserving a requested count.
    fn success(
        messages: Vec<SearchMessageResult>,
        has_more: bool,
        next_offset: Option<u32>,
        total_matches: Option<u64>,
    ) -> Self {
        Self {
            outcome: ResponseOutcome::Success,
            messages,
            has_more,
            next_offset,
            total_matches,
            guidance: None,
        }
    }
}

impl From<SearchMessagesOutput> for SearchMessagesResponse {
    fn from(output: SearchMessagesOutput) -> Self {
        Self {
            outcome: output.outcome,
            messages: output.messages,
            has_more: output.has_more,
            next_offset: output.next_offset,
            guidance: output.guidance,
        }
    }
}

/// Parse a date string (YYYY-MM-DD) to Unix timestamp (start of day UTC).
fn parse_date(date_str: &str) -> Option<i64> {
    let format = time::macros::format_description!("[year]-[month]-[day]");
    let date = time::Date::parse(date_str, format).ok()?;
    Some(date.midnight().assume_utc().unix_timestamp())
}

fn preview_text(body: &str) -> String {
    body.trim().chars().take(200).collect()
}

#[derive(Debug)]
struct PageRequest {
    limit: u32,
    offset: u32,
}

impl PageRequest {
    fn next_offset(&self, rows: &mut Vec<MessageRow>) -> Result<Option<u32>, MailMcpError> {
        if rows.len() <= self.limit as usize {
            return Ok(None);
        }
        rows.truncate(self.limit as usize);
        self.offset.checked_add(self.limit).map(Some).ok_or_else(|| {
            MailMcpError::Validation(format!(
                "Cannot continue past offset {} with limit {}. Narrow the search and restart from offset 0.",
                self.offset, self.limit
            ))
        })
    }
}

fn validate_filters(params: &SearchMessagesInput) -> Result<(), String> {
    let filters = [
        (
            match params.subject_match {
                SubjectMatch::Literal => "subject_query in literal mode",
                SubjectMatch::Tokens => "subject_query",
            },
            &params.subject_query,
        ),
        ("date_from", &params.date_from),
        ("date_to", &params.date_to),
        ("sender", &params.sender),
        ("participant", &params.participant),
        ("account", &params.account),
        ("mailbox", &params.mailbox),
    ];
    if filters.iter().all(|(_, value)| value.is_none()) {
        return Err(
            "At least one filter must be provided: subject_query, date_from, date_to, sender, participant, account, or mailbox.".to_string(),
        );
    }

    for (name, value) in filters {
        if let Some(text) = value
            && (text.trim().is_empty() || text.contains('\0'))
        {
            return Err(format!(
                "{name} must be non-blank and contain no NUL characters."
            ));
        }
    }
    Ok(())
}

fn validate_params(params: &SearchMessagesInput) -> Result<PageRequest, String> {
    validate_filters(params)?;
    if !(1..=100).contains(&params.limit) {
        return Err(format!(
            "limit must be between 1 and 100, got {}. Use offset to paginate beyond 100 results",
            params.limit
        ));
    }

    Ok(PageRequest {
        limit: params.limit,
        offset: params.offset,
    })
}

fn parse_date_range(params: &SearchMessagesInput) -> Result<(Option<i64>, Option<i64>), String> {
    let date_from_ts = match params.date_from.as_deref() {
        Some(date) => Some(
            parse_date(date)
                .ok_or_else(|| format!("Invalid date_from format: {date}. Expected YYYY-MM-DD"))?,
        ),
        None => None,
    };

    let date_to_ts = match params.date_to.as_deref() {
        Some(date_str) => Some(
            parse_date(date_str).ok_or_else(|| {
                format!("Invalid date_to format: {date_str}. Expected YYYY-MM-DD")
            })? + 86_399,
        ),
        None => None,
    };

    if let (Some(from), Some(to)) = (date_from_ts, date_to_ts)
        && from > to
    {
        return Err("date_from must be on or before date_to.".into());
    }
    Ok((date_from_ts, date_to_ts))
}

struct Hydration<'a> {
    config: &'a MailConfig,
    locator: &'a EmlxLocator<'a>,
    epoch: i64,
    preview: bool,
}

impl Hydration<'_> {
    fn hydrate(
        &self,
        row: &MessageRow,
        metadata: Option<&crate::db::MessageMetadata>,
    ) -> SearchMessageResult {
        let mut meta = MessageMeta::from_row(row, self.epoch);
        if let Some(data) = metadata {
            meta = meta.with_attachment_count(data.attachment_count);
        }
        if self.preview {
            let summary = metadata
                .and_then(|m| m.summary.as_deref())
                .map(preview_text)
                .filter(|text| !text.is_empty());
            if let Some(text) = summary.or_else(|| self.file_preview(row)) {
                meta = meta.with_body_preview(text);
            }
        }
        SearchMessageResult {
            id: meta.id,
            subject: meta.subject,
            from: meta.from,
            date_sent: meta.date_sent,
            mailbox: meta.mailbox,
            attachment_count: meta.attachment_count,
            body_preview: meta.body_preview,
        }
    }

    fn file_preview(&self, row: &MessageRow) -> Option<String> {
        let path = self
            .locator
            .locate_row(self.config, row, crate::mail::locator::LookupMode::Quick)
            .ok()??;
        let (parsed, _) = read_revision(&path, Payloads::Body).ok()?;
        let body = parsed.body_text.or_else(|| {
            parsed
                .body_html
                .as_deref()
                .map(crate::mail::html_to_plain_text)
        })?;
        let text = preview_text(&body);
        (!text.is_empty()).then_some(text)
    }
}

/// Resolve a human-friendly account filter value to a canonical account ID
/// against the authorized Scope only.
///
/// Filtering `account_metadata` to `allowed_account_ids` before selector
/// resolution ensures unauthorized accounts are never disclosed by error
/// messages or ambiguity failures.
///
/// Returns `Ok(None)` when no filter is provided (no restriction needed).
/// Returns `Ok(Some(canonical_id))` when the filter resolves within Scope.
/// Returns `Err(MailMcpError::Validation)` with identical guidance for both
/// unknown and out-of-scope account selectors.
fn resolve_account_filter(
    filter_value: Option<&str>,
    account_metadata: &std::collections::HashMap<String, crate::accounts::AccountMetadata>,
    allowed_account_ids: Option<&[String]>,
) -> Result<Option<String>, MailMcpError> {
    let Some(value) = filter_value else {
        return Ok(None);
    };

    let not_matched = || {
        MailMcpError::Validation(format!(
            "Account filter \"{value}\" did not match any available account. \
             Use list_accounts to see available account names, emails, or IDs."
        ))
    };

    let id = value.trim();
    if id.contains("://") {
        if crate::db::mailbox_account_id(&format!("{id}/")).as_deref() == Some(id)
            && allowed_account_ids.is_none_or(|ids| ids.iter().any(|allowed| allowed == id))
        {
            return Ok(Some(id.to_owned()));
        }
        return Err(not_matched());
    }
    if account_metadata.is_empty() {
        return Err(MailMcpError::Validation(format!(
            "Account filter \"{value}\" cannot be resolved without account metadata. \
             Use a canonical account ID from list_accounts (e.g. ews://UUID)."
        )));
    }

    let available = account_metadata
        .values()
        .filter(|account| allowed_account_ids.is_none_or(|ids| ids.contains(&account.account_id)));
    let canonical = crate::accounts::resolve_one(value, available).map_err(|_| not_matched())?;
    Ok(Some(canonical.to_owned()))
}

/// Build the guidance for an empty Page from the request and its scoped outcome.
///
/// The guidance never probes the index for an address: an address that is only
/// reachable outside the Scope would otherwise change the advice for two
/// requests whose scoped outcome is identical.
fn build_not_found_guidance(params: &SearchMessagesInput) -> String {
    if params.offset > 0 {
        return format!(
            "No rows at offset {} with these Filters, so this Page closes the traversal. \
             Restart at offset 0 with the same Filters to re-scan.",
            params.offset
        );
    }

    if let Some(sender) = params.sender.as_deref() {
        return format!(
            "No messages from \"{sender}\" match these Filters. \
             Verify the address with list_accounts and check the Filters before broadening."
        );
    }

    if let Some(participant) = params.participant.as_deref() {
        return format!(
            "No messages with participant \"{participant}\" match these Filters. \
             Verify the address with list_accounts and check the Filters before broadening."
        );
    }

    "No messages match these Filters. Check the subject query and the date range \
     before broadening."
        .to_string()
}

#[derive(Debug)]
struct Search {
    input: SearchMessagesInput,
    page: PageRequest,
    filters: SearchParams,
    subject: Option<SubjectCriterion>,
}

impl Search {
    fn prepare(config: &MailConfig, input: SearchMessagesInput) -> Result<Self, MailMcpError> {
        let page = validate_params(&input).map_err(MailMcpError::Validation)?;
        let (date_from, date_to) = parse_date_range(&input).map_err(MailMcpError::Validation)?;
        let subject =
            SubjectCriterion::try_new(input.subject_match, input.subject_query.as_deref())?;
        let account = resolve_account_filter(
            input.account.as_deref(),
            &config.account_metadata,
            config.allowed_account_ids(),
        )?;
        // The repository owns its filters. Keep the request for empty-page guidance.
        let filters = SearchParams {
            subject_query: None,
            date_from,
            date_to,
            account,
            sender: input.sender.clone(),
            participant: input.participant.clone(),
            allowed_accounts: config.allowed_account_ids().map(<[String]>::to_vec),
            mailbox: input.mailbox.clone(),
            limit: page.limit + 1,
            offset: page.offset,
        };
        Ok(Self {
            input,
            page,
            filters,
            subject,
        })
    }

    fn execute(
        self,
        config: &MailConfig,
        repo: &dyn MailRepository,
        locator: &EmlxLocator<'_>,
    ) -> Result<SearchMessagesOutput, MailMcpError> {
        let read = repo.read_search(
            self.filters,
            self.subject.as_ref(),
            self.input.include_total,
        )?;
        let MessagePage {
            mut rows,
            total_matches,
        } = read.page;
        if rows.is_empty() {
            return Ok(SearchMessagesOutput::not_found(
                build_not_found_guidance(&self.input),
                total_matches,
            ));
        }
        let next_offset = self.page.next_offset(&mut rows)?;
        let hydration = Hydration {
            config,
            locator,
            epoch: repo.detect_epoch_offset()?,
            preview: self.input.include_body_preview,
        };
        let messages = rows
            .iter()
            .map(|row| hydration.hydrate(row, read.metadata.get(&row.rowid)))
            .collect();
        tracing::debug!(
            rows = rows.len(),
            has_more = next_offset.is_some(),
            "search complete"
        );
        Ok(SearchMessagesOutput::success(
            messages,
            next_offset.is_some(),
            next_offset,
            total_matches,
        ))
    }
}

/// Search the scoped index through an existing repository.
pub(crate) fn search_index(
    config: &MailConfig,
    repo: &dyn MailRepository,
    locator: &EmlxLocator<'_>,
    params: SearchMessagesInput,
) -> Result<SearchMessagesOutput, MailMcpError> {
    Search::prepare(config, params)?.execute(config, repo, locator)
}

/// Run search with literal matching and optional totals for existing Rust callers.
///
/// # Errors
/// Returns validation or storage failures.
pub async fn search_messages_with_options(
    config: &MailConfig,
    repo: Arc<dyn MailRepository>,
    _attachment_store: Arc<dyn crate::mail::AttachmentStore>,
    locator: &EmlxLocator<'_>,
    params: SearchMessagesInput,
) -> Result<SearchMessagesOutput, MailMcpError> {
    search_index(config, repo.as_ref(), locator, params)
}

/// Run the tool from the public [`SearchMessagesParams`] shape, dropping any
/// requested count.
///
/// Kept for callers that do not carry a match mode; the mode defaults to
/// `tokens`.
pub async fn search_messages_with_repo(
    config: &MailConfig,
    repo: Arc<dyn MailRepository>,
    store: Arc<dyn crate::mail::AttachmentStore>,
    locator: &EmlxLocator<'_>,
    params: SearchMessagesParams,
) -> Result<SearchMessagesResponse, MailMcpError> {
    search_messages_with_options(config, repo, store, locator, params.into())
        .await
        .map(Into::into)
}

/// Public async tool function for the MCP handler.
/// Uses the provided repository and attachment store from the server context.
pub async fn search_messages_async(
    repo: Arc<dyn MailRepository>,
    store: Arc<dyn crate::mail::AttachmentStore>,
    config: &MailConfig,
    locator: &EmlxLocator<'_>,
    params: SearchMessagesParams,
) -> Result<SearchMessagesResponse, MailMcpError> {
    search_messages_with_repo(config, repo, store, locator, params).await
}

/// Public sync tool function for CLI usage.
/// Validates the request before opening the local index.
pub fn search_messages(
    config: &MailConfig,
    params: SearchMessagesParams,
) -> Result<SearchMessagesResponse, MailMcpError> {
    search_messages_with_options_sync(config, params, SubjectMatch::Tokens, false).map(Into::into)
}

/// Public sync tool function for CLI usage with every search option.
///
/// # Errors
///
/// Returns [`MailMcpError::Validation`] when `literal` is requested without a
/// non-blank `subject_query`.
pub fn search_messages_with_options_sync(
    config: &MailConfig,
    params: SearchMessagesParams,
    subject_match: SubjectMatch,
    include_total: bool,
) -> Result<SearchMessagesOutput, MailMcpError> {
    let mut input = SearchMessagesInput::from(params);
    input.subject_match = subject_match;
    input.include_total = include_total;
    run_search_sync(config, input)
}

fn run_search_sync(
    config: &MailConfig,
    params: SearchMessagesInput,
) -> Result<SearchMessagesOutput, MailMcpError> {
    let search = Search::prepare(config, params)?;
    let repo = crate::db::SqliteMailRepository::new(config.envelope_db_path())?;
    let registry = crate::mail::CacheRegistry::new();
    search.execute(config, &repo, &EmlxLocator::new(&registry))
}

#[cfg(test)]
mod tests {
    #[test]
    fn date_parser_preserves_calendar_dates() {
        assert_eq!(super::parse_date("1970-01-01"), Some(0));
        assert_eq!(super::parse_date("2000-02-29"), Some(951782400));
        assert_eq!(super::parse_date("2024-02-29"), Some(1709164800));
        assert_eq!(super::parse_date("1900-02-29"), None);
        assert_eq!(super::parse_date("2023-02-29"), None);
        assert_eq!(super::parse_date("2024-13-01"), None);
    }

    use super::*;
    use crate::config::MailConfig;
    use crate::db::MessageRow;
    use crate::mail::CacheRegistry;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tempfile::TempDir;

    type FakeMailRepository = crate::db::FakeMailRepository;

    fn test_locator() -> EmlxLocator<'static> {
        use std::sync::LazyLock;
        static REGISTRY: LazyLock<CacheRegistry> = LazyLock::new(CacheRegistry::new);
        EmlxLocator::new(&REGISTRY)
    }

    fn make_test_config() -> (TempDir, MailConfig) {
        let temp_dir = TempDir::new().unwrap();
        let mail_directory = temp_dir.path().to_path_buf();
        let db_dir = mail_directory.join("V10").join("MailData");
        std::fs::create_dir_all(&db_dir).unwrap();
        std::fs::write(db_dir.join("Envelope Index"), b"sqlite placeholder").unwrap();
        let config = MailConfig::new(
            mail_directory,
            "V10".to_string(),
            None,
            HashMap::new(),
            None,
        )
        .unwrap();
        (temp_dir, config)
    }

    fn make_fake_repo() -> (FakeMailRepository, Arc<FakeMailRepository>) {
        let repo = FakeMailRepository::default();
        let arc = Arc::new(repo.clone());
        (repo, arc)
    }

    #[tokio::test]
    async fn search_with_no_filters_returns_error() {
        let (_temp, config) = make_test_config();
        let (_repo, repo_arc) = make_fake_repo();
        let store = Arc::new(crate::mail::FakeAttachmentStore::default());

        let params = SearchMessagesParams {
            subject_query: None,
            date_from: None,
            date_to: None,
            sender: None,
            participant: None,
            account: None,
            mailbox: None,
            limit: 20,
            offset: 0,
            include_body_preview: false,
        };
        let err = search_messages_with_repo(&config, repo_arc, store, &test_locator(), params)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("At least one filter"));
    }

    #[tokio::test]
    async fn search_rejects_limit_over_100() {
        let (_temp, config) = make_test_config();
        let (_repo, repo_arc) = make_fake_repo();
        let store = Arc::new(crate::mail::FakeAttachmentStore::default());

        let params = SearchMessagesParams {
            subject_query: Some("test".to_string()),
            date_from: None,
            date_to: None,
            sender: None,
            participant: None,
            account: None,
            mailbox: None,
            limit: 101,
            offset: 0,
            include_body_preview: false,
        };
        let err = search_messages_with_repo(&config, repo_arc, store, &test_locator(), params)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("limit must be between 1 and 100"));
    }

    /// Repository double that ignores `offset`, so a page can still report more
    /// rows even when the requested offset already sits at the top of `u32`.
    ///
    /// The SQLite backend cannot reach that state: skipping four billion rows
    /// always returns an empty page first. The overflow check therefore lives
    /// at the tool's domain boundary, not in the SQL layer.
    #[derive(Debug)]
    struct OffsetBlindRepo {
        inner: FakeMailRepository,
    }

    impl MailRepository for OffsetBlindRepo {
        fn search_messages(&self, params: SearchParams) -> Result<Vec<MessageRow>, MailMcpError> {
            self.inner.search_messages(SearchParams {
                offset: 0,
                ..params
            })
        }

        fn get_message(&self, id: i64) -> Result<Option<MessageRow>, MailMcpError> {
            self.inner.get_message(id)
        }

        fn get_recipients(&self, message_id: i64) -> Result<Vec<(String, i32)>, MailMcpError> {
            self.inner.get_recipients(message_id)
        }

        fn list_mailboxes(&self) -> Result<Vec<(i64, String)>, MailMcpError> {
            self.inner.list_mailboxes()
        }

        fn list_accounts(&self) -> Result<Vec<crate::db::AccountRow>, MailMcpError> {
            self.inner.list_accounts()
        }

        fn count_messages_in_mailbox(&self, mailbox_id: i64) -> Result<i64, MailMcpError> {
            self.inner.count_messages_in_mailbox(mailbox_id)
        }

        fn address_exists(&self, address: &str) -> Result<bool, MailMcpError> {
            self.inner.address_exists(address)
        }

        fn get_message_metadata(
            &self,
            message_ids: &[i64],
        ) -> Result<HashMap<i64, crate::db::MessageMetadata>, MailMcpError> {
            self.inner.get_message_metadata(message_ids)
        }

        fn detect_epoch_offset(&self) -> Result<i64, MailMcpError> {
            self.inner.detect_epoch_offset()
        }

        fn as_any(&self) -> &dyn std::any::Any {
            &self.inner
        }
    }

    #[test]
    fn default_count_detects_a_repository_that_repeats_a_full_page() {
        let repo = OffsetBlindRepo {
            inner: FakeMailRepository::default(),
        };
        for rowid in 1..=201 {
            repo.inner.messages.lock().expect("messages").insert(
                rowid,
                MessageRow {
                    rowid,
                    subject: None,
                    sender: None,
                    mailbox_url: None,
                    date_sent: None,
                    date_received: Some(0),
                    message_id: None,
                    global_message_id: None,
                    message_id_header: None,
                },
            );
        }
        let params = SearchParams {
            offset: 20,
            limit: 1,
            ..Default::default()
        };
        assert_eq!(
            repo.inner
                .count_messages_matching(&params, None)
                .expect("all pages"),
            201
        );
        assert!(repo.count_messages_matching(&params, None).is_err());
    }

    #[tokio::test]
    async fn search_when_next_offset_would_overflow_then_returns_validation_error() {
        let (_temp, config) = make_test_config();
        let (repo, _shared) = make_fake_repo();

        for rowid in 1..=25 {
            let message = MessageRow {
                rowid,
                subject: Some("TieBreak Subject".to_string()),
                sender: Some("alice@example.com".to_string()),
                mailbox_url: Some("imap://test@example.com/INBOX".to_string()),
                date_sent: Some(1_000_000_000 + rowid),
                date_received: Some(1_000_000_000 + rowid),
                message_id: Some(format!("<tie{rowid}@mail>")),
                global_message_id: Some(rowid),
                message_id_header: Some(format!("<tie{rowid}@mail>")),
            };
            repo.messages.lock().unwrap().insert(rowid, message);
        }

        let repo: Arc<dyn MailRepository> = Arc::new(OffsetBlindRepo { inner: repo });
        let store = Arc::new(crate::mail::FakeAttachmentStore::default());

        let params = SearchMessagesParams {
            subject_query: Some("TieBreak".to_string()),
            date_from: None,
            date_to: None,
            sender: None,
            participant: None,
            account: None,
            mailbox: None,
            limit: 10,
            offset: u32::MAX,
            include_body_preview: false,
        };

        let err = search_messages_with_repo(&config, repo, store, &test_locator(), params)
            .await
            .expect_err("an unrepresentable continuation offset must be rejected");

        std::assert_matches!(
            err,
            MailMcpError::Validation(_),
            "expected a validation failure, got: {err:?}"
        );
        assert!(
            err.to_string().contains("restart from offset 0"),
            "the rejection must tell the caller how to continue: {err}"
        );
    }

    #[tokio::test]
    async fn search_finds_matching_messages() {
        let (_temp, config) = make_test_config();
        let (repo, repo_arc) = make_fake_repo();

        let msg = MessageRow {
            rowid: 42,
            subject: Some("Test Subject".to_string()),
            sender: Some("sender@example.com".to_string()),
            mailbox_url: Some("imap://test@example.com/INBOX".to_string()),
            date_sent: Some(1000000000),
            date_received: Some(1000000000),
            message_id: Some("<test@msg>".to_string()),
            global_message_id: Some(1),
            message_id_header: Some("<test@msg>".to_string()),
        };
        repo.messages.lock().unwrap().insert(42, msg);

        let store = Arc::new(crate::mail::FakeAttachmentStore::default());

        let params = SearchMessagesParams {
            subject_query: Some("Test".to_string()),
            date_from: None,
            date_to: None,
            sender: None,
            participant: None,
            account: None,
            mailbox: None,
            limit: 20,
            offset: 0,
            include_body_preview: false,
        };
        let result = search_messages_with_repo(&config, repo_arc, store, &test_locator(), params)
            .await
            .unwrap();
        assert_eq!(result.messages.len(), 1);
        assert_eq!(result.messages[0].subject, "Test Subject");
    }

    #[tokio::test]
    async fn search_by_sender_works() {
        let (_temp, config) = make_test_config();
        let (repo, repo_arc) = make_fake_repo();

        let msg = MessageRow {
            rowid: 1,
            subject: Some("Hello".to_string()),
            sender: Some("alice@example.com".to_string()),
            mailbox_url: Some("imap://test/INBOX".to_string()),
            date_sent: Some(1000),
            date_received: Some(1000),
            message_id: None,
            global_message_id: None,
            message_id_header: None,
        };
        repo.messages.lock().unwrap().insert(1, msg);

        let store = Arc::new(crate::mail::FakeAttachmentStore::default());

        let params = SearchMessagesParams {
            subject_query: None,
            date_from: None,
            date_to: None,
            sender: Some("alice@example.com".to_string()),
            participant: None,
            account: None,
            mailbox: None,
            limit: 20,
            offset: 0,
            include_body_preview: false,
        };
        let result = search_messages_with_repo(
            &config,
            repo_arc.clone(),
            store.clone(),
            &test_locator(),
            params,
        )
        .await
        .unwrap();
        assert_eq!(result.messages.len(), 1);

        // Wrong sender should return empty
        let params = SearchMessagesParams {
            subject_query: None,
            date_from: None,
            date_to: None,
            sender: Some("bob@example.com".to_string()),
            participant: None,
            account: None,
            mailbox: None,
            limit: 20,
            offset: 0,
            include_body_preview: false,
        };
        let result = search_messages_with_repo(&config, repo_arc, store, &test_locator(), params)
            .await
            .unwrap();
        assert!(result.messages.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sync_search_messages_works_inside_tokio_runtime() {
        check_sync_search();
    }

    #[tokio::test]
    async fn sync_search_messages_works_inside_current_thread_runtime() {
        check_sync_search();
    }

    fn check_sync_search() {
        let (_temp, config) = make_test_config();
        // Remove placeholder and create a real SQLite database
        let db_path = config.envelope_db_path();
        std::fs::remove_file(&db_path).expect("remove placeholder");
        let conn = rusqlite::Connection::open(&db_path).expect("create db");
        conn.execute_batch(
            r#"
            CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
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
            CREATE TABLE subjects (ROWID INTEGER PRIMARY KEY, subject TEXT);
            CREATE TABLE addresses (ROWID INTEGER PRIMARY KEY, address TEXT);
            CREATE TABLE sender_addresses (sender INTEGER PRIMARY KEY, address INTEGER REFERENCES addresses);
            CREATE TABLE summaries (ROWID INTEGER PRIMARY KEY, summary TEXT);
            CREATE TABLE attachments (ROWID INTEGER PRIMARY KEY, message INTEGER REFERENCES messages, attachment_id TEXT, name TEXT);
            CREATE TABLE message_global_data (ROWID INTEGER PRIMARY KEY, message_id INTEGER, message_id_header TEXT);
            CREATE TABLE recipients (message INTEGER REFERENCES messages, address INTEGER REFERENCES addresses, type INTEGER);
            INSERT INTO subjects VALUES (1, 'Test Subject');
            INSERT INTO addresses VALUES (1, 'test@example.com');
            INSERT INTO sender_addresses VALUES (1, 1);
            INSERT INTO mailboxes VALUES (1, 'imap://test/INBOX');
            INSERT INTO message_global_data VALUES (10, 111, '<msg1@mail>');
            INSERT INTO messages VALUES (1, 1, 1, 1, NULL, 748051200, 748051200, '<msg1@mail>', 10);
            "#,
        )
        .expect("seed db");
        drop(conn);

        let params = SearchMessagesParams {
            subject_query: Some("Test Subject".to_string()),
            date_from: None,
            date_to: None,
            sender: None,
            participant: None,
            account: None,
            mailbox: None,
            limit: 20,
            offset: 0,
            include_body_preview: false,
        };

        let result = search_messages(&config, params).expect("sync search inside tokio runtime");
        assert_eq!(result.messages.len(), 1);
        assert_eq!(result.messages[0].subject, "Test Subject");
    }

    #[tokio::test]
    async fn has_more_false_when_results_fit_exactly_in_limit() {
        let (_temp, config) = make_test_config();
        let (repo, repo_arc) = make_fake_repo();
        let store = Arc::new(crate::mail::FakeAttachmentStore::default());

        for i in 1..=3 {
            let msg = MessageRow {
                rowid: i,
                subject: Some(format!("Subject {i}")),
                sender: Some("sender@example.com".to_string()),
                mailbox_url: Some("imap://test/INBOX".to_string()),
                date_sent: Some(1000 + i),
                date_received: Some(1000 + i),
                message_id: None,
                global_message_id: None,
                message_id_header: None,
            };
            repo.messages.lock().unwrap().insert(i, msg);
        }

        let params = SearchMessagesParams {
            subject_query: Some("Subject".to_string()),
            date_from: None,
            date_to: None,
            sender: None,
            participant: None,
            account: None,
            mailbox: None,
            limit: 3,
            offset: 0,
            include_body_preview: false,
        };
        let result = search_messages_with_repo(&config, repo_arc, store, &test_locator(), params)
            .await
            .unwrap();
        assert_eq!(result.messages.len(), 3);
        assert!(
            !result.has_more,
            "has_more should be false when all results fit in limit"
        );
        assert!(result.next_offset.is_none());
    }

    #[tokio::test]
    async fn has_more_true_when_more_results_exist() {
        let (_temp, config) = make_test_config();
        let (repo, repo_arc) = make_fake_repo();
        let store = Arc::new(crate::mail::FakeAttachmentStore::default());

        for i in 1..=5 {
            let msg = MessageRow {
                rowid: i,
                subject: Some(format!("Subject {i}")),
                sender: Some("sender@example.com".to_string()),
                mailbox_url: Some("imap://test/INBOX".to_string()),
                date_sent: Some(1000 + i),
                date_received: Some(1000 + i),
                message_id: None,
                global_message_id: None,
                message_id_header: None,
            };
            repo.messages.lock().unwrap().insert(i, msg);
        }

        let params = SearchMessagesParams {
            subject_query: Some("Subject".to_string()),
            date_from: None,
            date_to: None,
            sender: None,
            participant: None,
            account: None,
            mailbox: None,
            limit: 3,
            offset: 0,
            include_body_preview: false,
        };
        let result = search_messages_with_repo(&config, repo_arc, store, &test_locator(), params)
            .await
            .unwrap();
        assert_eq!(result.messages.len(), 3);
        assert!(
            result.has_more,
            "has_more should be true when more results exist"
        );
        assert_eq!(result.next_offset, Some(3));
    }

    #[tokio::test]
    async fn last_page_has_more_false() {
        let (_temp, config) = make_test_config();
        let (repo, repo_arc) = make_fake_repo();
        let store = Arc::new(crate::mail::FakeAttachmentStore::default());

        for i in 1..=5 {
            let msg = MessageRow {
                rowid: i,
                subject: Some(format!("Subject {i}")),
                sender: Some("sender@example.com".to_string()),
                mailbox_url: Some("imap://test/INBOX".to_string()),
                date_sent: Some(1000 + i),
                date_received: Some(1000 + i),
                message_id: None,
                global_message_id: None,
                message_id_header: None,
            };
            repo.messages.lock().unwrap().insert(i, msg);
        }

        // Page 2 (offset=3, limit=3) should return 2 results with has_more=false
        let params = SearchMessagesParams {
            subject_query: Some("Subject".to_string()),
            date_from: None,
            date_to: None,
            sender: None,
            participant: None,
            account: None,
            mailbox: None,
            limit: 3,
            offset: 3,
            include_body_preview: false,
        };
        let result = search_messages_with_repo(&config, repo_arc, store, &test_locator(), params)
            .await
            .unwrap();
        assert_eq!(result.messages.len(), 2);
        assert!(!result.has_more, "last page should have has_more=false");
        assert!(result.next_offset.is_none());
    }

    #[tokio::test]
    async fn offset_past_end_returns_not_found() {
        let (_temp, config) = make_test_config();
        let (repo, repo_arc) = make_fake_repo();
        let store = Arc::new(crate::mail::FakeAttachmentStore::default());

        for i in 1..=3 {
            let msg = MessageRow {
                rowid: i,
                subject: Some(format!("Subject {i}")),
                sender: Some("sender@example.com".to_string()),
                mailbox_url: Some("imap://test/INBOX".to_string()),
                date_sent: Some(1000 + i),
                date_received: Some(1000 + i),
                message_id: None,
                global_message_id: None,
                message_id_header: None,
            };
            repo.messages.lock().unwrap().insert(i, msg);
        }

        let params = SearchMessagesParams {
            subject_query: Some("Subject".to_string()),
            date_from: None,
            date_to: None,
            sender: None,
            participant: None,
            account: None,
            mailbox: None,
            limit: 3,
            offset: 100,
            include_body_preview: false,
        };
        let result = search_messages_with_repo(&config, repo_arc, store, &test_locator(), params)
            .await
            .unwrap();
        assert!(result.messages.is_empty());
        assert!(!result.has_more);
        assert!(result.next_offset.is_none());
    }

    // --- resolve_account_filter unit tests ---

    fn make_metadata(
        accounts: impl IntoIterator<Item = (&'static str, &'static str, &'static str)>,
    ) -> HashMap<String, crate::accounts::AccountMetadata> {
        accounts
            .into_iter()
            .map(|(id, name, email)| {
                (
                    id.to_string(),
                    crate::accounts::AccountMetadata {
                        account_id: id.to_string(),
                        account_name: Some(name.to_string()),
                        email: Some(email.to_string()),
                        username: None,
                        source_identifier: id.trim_start_matches("ews://").to_string(),
                        account_type: "ews".to_string(),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn resolve_account_filter_none_returns_none() {
        let metadata = make_metadata([]);
        let result = resolve_account_filter(None, &metadata, None).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn resolve_account_filter_resolves_by_name() {
        let metadata = make_metadata([("ews://work", "Work Email", "user@work.example.com")]);
        let result = resolve_account_filter(Some("Work Email"), &metadata, None).unwrap();
        assert_eq!(result.as_deref(), Some("ews://work"));
    }

    #[test]
    fn resolve_account_filter_resolves_by_email() {
        let metadata = make_metadata([("ews://work", "Work Email", "user@work.example.com")]);
        let result =
            resolve_account_filter(Some("user@work.example.com"), &metadata, None).unwrap();
        assert_eq!(result.as_deref(), Some("ews://work"));
    }

    #[test]
    fn resolve_account_filter_resolves_by_canonical_id() {
        let metadata = make_metadata([("ews://work", "Work Email", "user@work.example.com")]);
        let result = resolve_account_filter(Some("ews://work"), &metadata, None).unwrap();
        assert_eq!(result.as_deref(), Some("ews://work"));
    }

    #[test]
    fn canonical_filter_when_metadata_is_partial_still_obeys_scope() {
        let metadata = make_metadata([("ews://work", "Work", "work@example.org")]);
        let id = "imap://other";
        assert_eq!(
            resolve_account_filter(Some(id), &metadata, None)
                .unwrap()
                .as_deref(),
            Some(id)
        );
        assert!(resolve_account_filter(Some(id), &metadata, Some(&["ews://work".into()])).is_err());
    }

    #[test]
    fn canonical_id_outside_scope_never_falls_back_to_a_case_insensitive_alias() {
        let metadata = make_metadata([("ews://Work", "Work", "work@example.org")]);
        let allowed = ["ews://Work".to_owned()];
        assert!(resolve_account_filter(Some("ews://work"), &metadata, Some(&allowed)).is_err());
    }

    #[test]
    fn resolve_account_filter_unresolvable_returns_validation_error() {
        let metadata = make_metadata([("ews://work", "Work Email", "user@work.example.com")]);
        let err = resolve_account_filter(Some("NoSuchAccount"), &metadata, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("did not match"), "unexpected error: {msg}");
        assert!(msg.contains("list_accounts"), "should guide user: {msg}");
    }

    #[test]
    fn resolve_account_filter_outside_scope_is_indistinguishable_from_unknown() {
        let metadata = make_metadata([
            ("ews://work", "Work Email", "user@work.example.com"),
            ("imap://personal", "Gmail", "me@gmail.com"),
        ]);
        let allowed = Some(vec!["ews://work".to_string()]);
        let out_of_scope =
            resolve_account_filter(Some("Gmail"), &metadata, allowed.as_deref()).unwrap_err();
        let unknown = resolve_account_filter(Some("NoSuchAccount"), &metadata, allowed.as_deref())
            .unwrap_err();

        let out_msg = out_of_scope.to_string();
        let unknown_msg = unknown.to_string();
        assert!(
            !out_msg.contains("imap://personal") && !out_msg.contains("excluded"),
            "must not disclose unauthorized canonical ID or exclusion: {out_msg}"
        );
        assert_eq!(
            out_msg.replace("Gmail", "<SELECTOR>"),
            unknown_msg.replace("NoSuchAccount", "<SELECTOR>")
        );
        assert!(
            out_msg.contains("list_accounts"),
            "should guide user: {out_msg}"
        );
    }

    #[test]
    fn resolve_account_filter_when_selector_matches_in_and_out_of_scope_then_resolves_in_scope() {
        let metadata = make_metadata([
            ("ews://work", "Gmail", "user@work.example.com"),
            ("imap://personal", "Gmail", "me@gmail.com"),
        ]);
        let allowed = Some(vec!["ews://work".to_string()]);
        let result = resolve_account_filter(Some("Gmail"), &metadata, allowed.as_deref()).unwrap();
        assert_eq!(result.as_deref(), Some("ews://work"));
    }

    #[test]
    fn resolve_account_filter_in_scope_passes() {
        let metadata = make_metadata([
            ("ews://work", "Work Email", "user@work.example.com"),
            ("imap://personal", "Gmail", "me@gmail.com"),
        ]);
        let allowed = Some(vec!["ews://work".to_string()]);
        let result =
            resolve_account_filter(Some("Work Email"), &metadata, allowed.as_deref()).unwrap();
        assert_eq!(result.as_deref(), Some("ews://work"));
    }

    #[test]
    fn resolve_account_filter_empty_metadata_errors_with_guidance() {
        let metadata = make_metadata([]);
        let err = resolve_account_filter(Some("Exchange"), &metadata, None).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("cannot be resolved without account metadata"),
            "should explain the problem: {msg}"
        );
        assert!(
            msg.contains("canonical account ID"),
            "should recommend a supported selector: {msg}"
        );
        assert!(
            msg.contains("list_accounts"),
            "should suggest list_accounts: {msg}"
        );
    }

    #[test]
    fn resolve_account_filter_empty_metadata_with_scope_also_errors() {
        let metadata = make_metadata([]);
        let allowed = Some(vec!["ews://allowed".to_string()]);
        let err =
            resolve_account_filter(Some("Exchange"), &metadata, allowed.as_deref()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("cannot be resolved without account metadata"),
            "should explain the problem: {msg}"
        );
    }

    #[test]
    fn search_input_mirrors_params_plus_the_new_options() {
        let params = serde_json::to_value(schemars::schema_for!(SearchMessagesParams))
            .expect("params schema");
        let input =
            serde_json::to_value(schemars::schema_for!(SearchMessagesInput)).expect("input schema");

        let params_properties = params["properties"].as_object().expect("params properties");
        let input_properties = input["properties"].as_object().expect("input properties");

        for (name, schema) in params_properties {
            for key in ["type", "default"] {
                assert_eq!(
                    input_properties.get(name).and_then(|field| field.get(key)),
                    schema.get(key),
                    "input field {name} must keep the params `{key}`"
                );
            }
        }

        let extra = input_properties
            .keys()
            .filter(|name| !params_properties.contains_key(*name))
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(
            extra,
            ["include_total", "subject_match"],
            "the input may only add the match mode and the count request"
        );

        assert_eq!(
            input.get("required"),
            params.get("required"),
            "the two shapes must require the same fields"
        );
    }

    #[tokio::test]
    async fn search_options_with_a_custom_repo_count_uses_the_default_page_contract() {
        // The production adapter overrides the page/count seam; the trait
        // defaults must still return a correct pair for other repositories.
        let (_temp, config) = make_test_config();
        let (repo, repo_arc) = make_fake_repo();
        for rowid in 1..=3 {
            let msg = MessageRow {
                rowid,
                subject: Some("Counted Subject".to_string()),
                sender: Some("sender@example.com".to_string()),
                mailbox_url: Some("imap://test/INBOX".to_string()),
                date_sent: Some(1000 + rowid),
                date_received: Some(1000 + rowid),
                message_id: None,
                global_message_id: None,
                message_id_header: None,
            };
            repo.messages.lock().unwrap().insert(rowid, msg);
        }
        let store = Arc::new(crate::mail::FakeAttachmentStore::default());

        let input = SearchMessagesInput {
            subject_query: Some("Counted".to_string()),
            date_from: None,
            date_to: None,
            sender: None,
            participant: None,
            account: None,
            mailbox: None,
            limit: 2,
            offset: 0,
            include_body_preview: false,
            include_total: true,
            subject_match: SubjectMatch::Tokens,
        };

        let result = search_messages_with_options(&config, repo_arc, store, &test_locator(), input)
            .await
            .expect("counted search on the default page contract");

        assert_eq!(result.total_matches, Some(3));
        assert_eq!(result.messages.len(), 2);
        assert!(result.has_more);
    }

    #[test]
    fn legacy_response_constructors_keep_their_shape() {
        let not_found = SearchMessagesResponse::not_found("no rows");
        assert_eq!(not_found.outcome, ResponseOutcome::NotFound);
        assert_eq!(not_found.guidance.as_deref(), Some("no rows"));
        assert!(!not_found.has_more);
        assert!(not_found.next_offset.is_none());
        assert!(not_found.messages.is_empty());

        let partial = SearchMessagesResponse::partial(Vec::new(), "more");
        assert_eq!(partial.outcome, ResponseOutcome::Partial);
        assert!(
            !partial.has_more,
            "an empty partial page has no continuation"
        );

        let success = SearchMessagesResponse::success(Vec::new(), true, Some(20));
        assert_eq!(success.outcome, ResponseOutcome::Success);
        assert!(success.has_more);
        assert_eq!(success.next_offset, Some(20));
    }

    #[tokio::test]
    async fn custom_repo_refuses_literal_without_an_override() {
        let (_temp, config) = make_test_config();
        let (_repo, repo_arc) = make_fake_repo();
        let store = Arc::new(crate::mail::FakeAttachmentStore::default());

        let params = SearchMessagesParams {
            subject_query: Some("Marker".to_string()),
            date_from: None,
            date_to: None,
            sender: None,
            participant: None,
            account: None,
            mailbox: None,
            limit: 20,
            offset: 0,
            include_body_preview: false,
        };
        let mut input = SearchMessagesInput::from(params);
        input.subject_match = SubjectMatch::Literal;

        let err = search_messages_with_options(&config, repo_arc, store, &test_locator(), input)
            .await
            .expect_err("the default repository cannot match literally");

        ::std::assert_matches!(err, MailMcpError::Validation(_));
        assert!(
            err.to_string().contains("literal subject match"),
            "the refusal must name the unsupported mode: {err}"
        );
    }

    #[tokio::test]
    async fn search_messages_async_legacy_entry_point_still_works() {
        // The released async entry point must keep returning the legacy shape.
        let (_temp, config) = make_test_config();
        let (repo, repo_arc) = make_fake_repo();
        repo.messages.lock().unwrap().insert(
            1,
            MessageRow {
                rowid: 1,
                subject: Some("Legacy Subject".to_string()),
                sender: Some("sender@example.com".to_string()),
                mailbox_url: Some("imap://test/INBOX".to_string()),
                date_sent: Some(1000),
                date_received: Some(1000),
                message_id: None,
                global_message_id: None,
                message_id_header: None,
            },
        );
        let store = Arc::new(crate::mail::FakeAttachmentStore::default());
        let params = SearchMessagesParams {
            subject_query: Some("Legacy".to_string()),
            date_from: None,
            date_to: None,
            sender: None,
            participant: None,
            account: None,
            mailbox: None,
            limit: 20,
            offset: 0,
            include_body_preview: false,
        };

        let response = search_messages_async(repo_arc, store, &config, &test_locator(), params)
            .await
            .expect("legacy async entry point");

        assert_eq!(response.outcome, ResponseOutcome::Success);
        assert_eq!(response.messages.len(), 1);
        assert_eq!(response.messages[0].subject, "Legacy Subject");
    }
}
