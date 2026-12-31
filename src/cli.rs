//! CLI interface for Apple Mail MCP tools.

pub mod commands;
pub mod execution;

pub mod skills;

use clap::{CommandFactory, FromArgMatches, Parser};

use crate::db::SubjectMatch;

/// CLI arguments for the Apple Mail tool.
#[derive(Debug, Parser)]
#[command(name = "rusty_apple_mail_mcp", version)]
#[command(about = "Apple Mail read-only tool - MCP server or CLI", long_about = None)]
pub struct Cli {
    /// Mail directory path (default: platform-specific Apple Mail location)
    #[arg(long, env = "APPLE_MAIL_DIR")]
    pub mail_directory: Option<std::path::PathBuf>,

    /// Apple Mail database version (default: V10)
    #[arg(long, env = "APPLE_MAIL_VERSION")]
    pub mail_version: Option<String>,

    /// Account selector(s) - comma-separated account identifiers or email addresses
    /// Defines the startup Scope (allowlist). All queries are intersected with this.
    #[arg(long, env = "APPLE_MAIL_ACCOUNT", alias = "account")]
    pub scope_account: Option<String>,

    /// Pretty-print JSON output (default: compact)
    #[arg(long, global = true, default_value = "false")]
    pub pretty: bool,

    /// Run as MCP server (stdin/stdout protocol)
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// CLI subcommands.
#[derive(Debug, Parser)]
pub enum Command {
    /// List all email accounts
    ListAccounts(ListAccountsArgs),
    /// Search messages
    Search(SearchArgs),
    /// Get a specific message by ID
    GetMessage(GetMessageArgs),
    /// Get attachment content
    GetAttachment(GetAttachmentArgs),
    /// List or print bundled agent skills
    Skills(skills::SkillsArgs),
}

/// Arguments for list_accounts command.
#[derive(Debug, Parser)]
pub struct ListAccountsArgs {
    /// Include mailboxes grouped by account
    #[arg(long, default_value = "false")]
    pub include_mailboxes: bool,
}

/// Arguments for search_messages command.
#[derive(Debug, Parser)]
pub struct SearchArgs {
    /// Text to search in subject (tokens by default; exact substring with --subject-match literal)
    #[arg(long)]
    pub subject_query: Option<String>,
    /// Start of date range (YYYY-MM-DD, inclusive)
    #[arg(long)]
    pub date_from: Option<String>,
    /// End of date range (YYYY-MM-DD, inclusive)
    #[arg(long)]
    pub date_to: Option<String>,
    /// Sender email address (case-insensitive exact match)
    #[arg(long)]
    pub sender: Option<String>,
    /// Recipient email address (To/CC exact match)
    #[arg(long)]
    pub participant: Option<String>,
    /// Account identifier from list-accounts (per-call Filter)
    #[arg(long)]
    pub account: Option<String>,
    /// Substring match against the mailbox URL path (subfolders included automatically;
    /// percent-encode multi-word names, e.g. `Sent%20Items`)
    #[arg(long)]
    pub mailbox: Option<String>,
    /// Maximum number of results (default 20, min 1, max 100)
    #[arg(long, default_value = "20")]
    pub limit: u32,
    /// Offset for pagination
    #[arg(long, default_value = "0")]
    pub offset: u32,
    /// Include ~200 character body preview
    #[arg(long, default_value = "false")]
    pub include_body_preview: bool,
}

/// Arguments for get_message command.
#[derive(Debug, Parser)]
pub struct GetMessageArgs {
    /// Message ID (required)
    #[arg(long, required = true)]
    pub message_id: String,
    /// Include message body (default: true)
    #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = true)]
    pub include_body: bool,
    /// Include attachment list (default: true)
    #[arg(long, action = clap::ArgAction::Set, num_args = 0..=1, default_missing_value = "true", default_value_t = true)]
    pub include_attachments_summary: bool,
    /// Include To/CC recipients (default: false)
    #[arg(long, default_value = "false")]
    pub include_recipients: bool,
    /// Byte offset for content window continuation
    #[arg(long, default_value = "0")]
    pub offset: usize,
    /// Target bytes per content window (positive, capped at 65536)
    #[arg(long, default_value_t = crate::server::content_delivery::DEFAULT_WINDOW_BYTES)]
    pub limit: usize,
    /// Source revision from a previous content window
    #[arg(long)]
    pub source_revision: Option<String>,
}

/// Arguments for get_attachment command.
#[derive(Debug, Parser)]
pub struct GetAttachmentArgs {
    /// Attachment identifier (format: "{message_id}:{attachment_index}")
    #[arg(long, required = true)]
    pub attachment_id: String,
    /// Parent message ID (needed to locate the attachment file)
    #[arg(long, required = true)]
    pub message_id: String,
    /// Byte offset for content window continuation
    #[arg(long, default_value = "0")]
    pub offset: usize,
    /// Target bytes per content window (positive, capped at 65536)
    #[arg(long, default_value_t = crate::server::content_delivery::DEFAULT_WINDOW_BYTES)]
    pub limit: usize,
    /// Source revision from a previous content window
    #[arg(long)]
    pub source_revision: Option<String>,
}

pub use commands::{get_attachment, get_message, list_accounts, search_messages};

/// Binary-only options for the `search` subcommand.
///
/// These are not fields on [`Cli`] or [`SearchArgs`]: the exported structs keep
/// their shape, and only the parser the process runs knows these flags.
#[derive(Debug, Clone, Default)]
pub struct SearchBinaryOptions {
    /// How `--subject-query` is matched (`tokens` by default).
    pub subject_match: SubjectMatch,
    /// Request the exact matching-row count for the same Filters.
    pub include_total: bool,
}

/// A parsed command line: the derived [`Cli`] plus the binary-only options.
#[derive(Debug)]
pub struct ParsedCli {
    /// The derived CLI shape, unchanged.
    pub cli: Cli,
    /// Options only the running binary understands.
    pub search: SearchBinaryOptions,
}

/// Parse a `--subject-match` value into a [`SubjectMatch`].
fn parse_subject_match(raw: &str) -> Result<SubjectMatch, String> {
    match raw {
        "tokens" => Ok(SubjectMatch::Tokens),
        "literal" => Ok(SubjectMatch::Literal),
        other => Err(format!(
            "invalid subject match mode {other:?}: expected \"tokens\" or \"literal\""
        )),
    }
}

/// The command the process actually parses: the derived [`Cli`] extended with
/// the options that are not part of the exported structs.
#[must_use]
pub fn runtime_command() -> clap::Command {
    let mut command = Cli::command();
    if let Some(search) = command.find_subcommand_mut("search") {
        // `Command::arg` consumes the command, so rebuild the subcommand in place.
        *search = search
            .clone()
            .arg(
                clap::Arg::new("subject-match")
                    .long("subject-match")
                    .value_name("MODE")
                    .value_parser(parse_subject_match)
                    .help("Subject match mode: tokens (default) or literal substring"),
            )
            .arg(
                clap::Arg::new("include-total")
                    .long("include-total")
                    .action(clap::ArgAction::SetTrue)
                    .help("Add total_matches, the exact matching-row count for these Filters"),
            );
    }
    command
}

/// Parse arguments with the runtime-extended command.
///
/// # Errors
///
/// Returns the clap error for unknown flags, invalid mode values, or missing
/// required arguments.
pub fn try_parse<I, T>(args: I) -> Result<ParsedCli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let matches = runtime_command().try_get_matches_from(args)?;
    let cli = Cli::from_arg_matches(&matches)?;
    let search_matches = matches.subcommand_matches("search");
    let search = SearchBinaryOptions {
        subject_match: search_matches
            .and_then(|search| search.get_one::<SubjectMatch>("subject-match").copied())
            .unwrap_or_default(),
        include_total: search_matches.is_some_and(|search| search.get_flag("include-total")),
    };
    Ok(ParsedCli { cli, search })
}

/// Parse the process arguments with the runtime-extended command.
///
/// Exits the process on a parse error, like [`Parser::parse`].
#[must_use]
pub fn parse() -> ParsedCli {
    match try_parse(std::env::args_os()) {
        Ok(parsed) => parsed,
        Err(err) if err.use_stderr() => {
            let error = crate::error::MailMcpError::Validation(err.to_string());
            let _ = execution::write_error(&error);
            std::process::exit(i32::from(execution::exit_code::USAGE));
        }
        Err(err) => err.exit(),
    }
}
