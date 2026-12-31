//! Shared message lookup helpers for read-only tool handlers.

use std::path::PathBuf;

use crate::config::MailConfig;
use crate::db::MailRepository;
use crate::db::MessageRow;
use crate::error::MailMcpError;
use crate::mail::EmlxLocator;

pub(crate) fn parse_message_id(id: &str) -> Result<i64, MailMcpError> {
    id.parse().map_err(|_| {
        MailMcpError::Validation(
            "Invalid message_id format. Expected a numeric ID from search results.".into(),
        )
    })
}

/// Load a message row only if it exists and belongs to an allowed account.
///
/// Out-of-scope messages return `Ok(None)` so callers cannot distinguish
/// between nonexistent messages and messages excluded by Scope.
///
/// # Errors
///
/// Returns an error if the database cannot be accessed.
pub(crate) fn load_accessible_message(
    config: &MailConfig,
    repo: &dyn MailRepository,
    message_id: i64,
) -> Result<Option<MessageRow>, MailMcpError> {
    let Some(row) = repo.get_message(message_id)? else {
        return Ok(None);
    };

    // Fail closed: with an allowlist active, a message without a mailbox URL
    // cannot be attributed to an allowed account and must stay invisible.
    let in_scope = row
        .mailbox_url
        .as_deref()
        .map(|mailbox_url| config.is_mailbox_allowed(mailbox_url))
        .unwrap_or_else(|| config.allowed_account_ids().is_none());

    if !in_scope {
        return Ok(None);
    }

    Ok(Some(row))
}

/// Resolve the on-disk `.emlx` path for a message row using all known hints.
pub(crate) fn locate_message_file(
    locator: &EmlxLocator<'_>,
    config: &MailConfig,
    row: &MessageRow,
) -> std::io::Result<Option<PathBuf>> {
    locator.locate_row(config, row, crate::mail::locator::LookupMode::Full)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::FakeMailRepository;
    use std::{collections::HashMap, fs};
    use tempfile::TempDir;

    fn make_test_config(
        temp_dir: &TempDir,
        allowed_account_ids: Option<Vec<String>>,
    ) -> MailConfig {
        let mail_directory = temp_dir.path().to_path_buf();
        let mail_version = "V10".to_string();
        let db_dir = mail_directory.join(&mail_version).join("MailData");
        fs::create_dir_all(&db_dir).expect("mail data dir");
        fs::write(db_dir.join("Envelope Index"), b"sqlite placeholder").expect("db file");
        MailConfig::new(
            mail_directory,
            mail_version,
            allowed_account_ids,
            HashMap::new(),
            None,
        )
        .expect("valid config")
    }

    fn repo_with_message(mailbox_url: Option<String>) -> FakeMailRepository {
        let repo = FakeMailRepository::default();
        repo.messages.lock().expect("messages lock").insert(
            1,
            crate::db::MessageRow {
                rowid: 1,
                subject: Some("Test Subject".to_string()),
                sender: Some("sender@example.com".to_string()),
                mailbox_url,
                date_sent: Some(0),
                date_received: Some(0),
                message_id: Some("<msg1@mail>".to_string()),
                global_message_id: Some(10),
                message_id_header: Some("<msg1@mail>".to_string()),
            },
        );
        repo
    }

    #[test]
    fn scoped_lookup_never_borrows_a_prefixed_account_directory() {
        let home = TempDir::new().expect("home");
        let config = make_test_config(&home, Some(vec!["imap://user@test".into()]));
        let repo = repo_with_message(Some("imap://user@test/INBOX".into()));
        let row = load_accessible_message(&config, &repo, 1)
            .expect("load")
            .expect("allowed");
        let dir = home.path().join("V10/IMAP-user@test/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        fs::write(dir.join("1.emlx"), "24\nMessage-ID: <msg1@mail>\n\n").expect("write");
        let registry = crate::mail::CacheRegistry::new();
        let locator = EmlxLocator::new(&registry);
        assert_eq!(
            locate_message_file(&locator, &config, &row).expect("lookup"),
            None
        );
    }

    #[test]
    fn load_accessible_message_hides_null_mailbox_url_when_scope_set() {
        let temp_dir = TempDir::new().expect("temp dir");
        let config = make_test_config(&temp_dir, Some(vec!["ews://work".to_string()]));
        let repo = repo_with_message(None);

        let result = load_accessible_message(&config, &repo, 1).expect("no db error");

        assert!(
            result.is_none(),
            "messages without a mailbox must be invisible while an allowlist is active"
        );
    }

    #[test]
    fn load_accessible_message_hides_unparseable_mailbox_url_when_scope_set() {
        let temp_dir = TempDir::new().expect("temp dir");
        let config = make_test_config(&temp_dir, Some(vec!["ews://work".to_string()]));
        let repo = repo_with_message(Some("no-scheme".to_string()));

        let result = load_accessible_message(&config, &repo, 1).expect("no db error");

        assert!(result.is_none());
    }

    #[test]
    fn load_accessible_message_hides_out_of_scope_account_identical_to_missing() {
        let temp_dir = TempDir::new().expect("temp dir");
        let config = make_test_config(&temp_dir, Some(vec!["ews://work".to_string()]));
        let repo = repo_with_message(Some("imap://personal/INBOX".to_string()));

        let out_of_scope = load_accessible_message(&config, &repo, 1).expect("no db error");
        let nonexistent = load_accessible_message(&config, &repo, 999).expect("no db error");

        assert!(out_of_scope.is_none());
        assert!(nonexistent.is_none());
    }

    #[test]
    fn load_accessible_message_allows_null_mailbox_url_without_scope() {
        let temp_dir = TempDir::new().expect("temp dir");
        let config = make_test_config(&temp_dir, None);
        let repo = repo_with_message(None);

        let result = load_accessible_message(&config, &repo, 1).expect("no db error");

        assert!(result.is_some());
    }

    #[test]
    fn load_accessible_message_allows_in_scope_mailbox_url() {
        let temp_dir = TempDir::new().expect("temp dir");
        let config = make_test_config(&temp_dir, Some(vec!["ews://work".to_string()]));
        let repo = repo_with_message(Some("ews://work/INBOX".to_string()));

        let result = load_accessible_message(&config, &repo, 1).expect("no db error");

        assert!(result.is_some());
    }
}
