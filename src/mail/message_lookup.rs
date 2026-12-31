//! Shared message lookup helpers for read-only tool handlers.

use super::locator::LocatedMessage;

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
    Ok(repo
        .get_message(message_id)?
        .filter(|row| is_accessible(config, row)))
}

pub(crate) fn is_accessible(config: &MailConfig, row: &MessageRow) -> bool {
    // A row without a mailbox cannot be attributed to an allowed account.
    row.mailbox_url.as_deref().map_or_else(
        || config.allowed_account_ids().is_none(),
        |url| config.is_mailbox_allowed(url),
    )
}

/// Resolve the on-disk `.emlx` path for a message row using all known hints.
pub(crate) fn locate_message_file(
    locator: &EmlxLocator<'_>,
    config: &MailConfig,
    row: &MessageRow,
) -> std::io::Result<Option<LocatedMessage>> {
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
    fn read_rejects_an_emlx_replaced_after_lookup() {
        let home = TempDir::new().expect("home");
        let config = make_test_config(&home, None);
        let repo = repo_with_message(Some("imap://a/INBOX".into()));
        let row = repo.get_message(1).expect("row").expect("present");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let path = dir.join("1.emlx");
        let write = |id: &str| {
            let text = format!("Message-ID: <{id}@mail>\nContent-Type: text/plain\n\nBody");
            fs::write(&path, format!("{}\n{text}", text.len())).expect("write");
        };
        let registry = crate::mail::CacheRegistry::new();
        let locator = EmlxLocator::new(&registry);
        for mode in [
            crate::mail::locator::LookupMode::Quick,
            crate::mail::locator::LookupMode::Full,
        ] {
            write("msg1");
            let located = locator
                .locate_row(&config, &row, mode)
                .expect("lookup")
                .expect("match");
            let original = path
                .metadata()
                .expect("metadata")
                .modified()
                .expect("mtime");
            write("msg2");
            fs::File::open(&path)
                .expect("open")
                .set_modified(original)
                .expect("restore mtime");
            assert!(
                crate::mail::parser::read_revision(&located, crate::mail::parser::Payloads::Body)
                    .is_err()
            );
        }
    }

    fn headerless_file() -> (TempDir, std::path::PathBuf, LocatedMessage) {
        let home = TempDir::new().expect("home");
        let config = make_test_config(&home, None);
        let repo = repo_with_message(Some("imap://a/INBOX".into()));
        let row = repo.get_message(1).expect("row").expect("present");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let path = dir.join("1.emlx");
        let text = "Content-Type: text/plain\n\nBody";
        fs::write(&path, format!("{}\n{text}", text.len())).expect("write");
        let registry = crate::mail::CacheRegistry::new();
        let locator = EmlxLocator::new(&registry);
        let file = locate_message_file(&locator, &config, &row)
            .expect("locate")
            .expect("found");
        (home, path, file)
    }

    #[cfg(unix)]
    #[test]
    fn in_place_rewrite_with_restored_mtime_invalidates_headerless_lookup() {
        let (_home, path, file) = headerless_file();
        let original = path.metadata().expect("before").modified().expect("mtime");
        let text = "Content-Type: text/plain\n\nLeak";
        fs::write(&path, format!("{}\n{text}", text.len())).expect("rewrite");
        fs::File::options()
            .write(true)
            .open(&path)
            .expect("open")
            .set_modified(original)
            .expect("restore mtime");
        let read = crate::mail::parser::read_revision(&file, crate::mail::parser::Payloads::Body);
        std::assert_matches!(read, Err(MailMcpError::Validation(_)));
    }

    #[test]
    fn removed_after_lookup_is_a_missing_body() {
        let (_home, path, file) = headerless_file();
        fs::remove_file(path).expect("simulate removal");
        let read = crate::mail::parser::read_revision(&file, crate::mail::parser::Payloads::Body);
        std::assert_matches!(read, Err(MailMcpError::BodyFileNotFound { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn headerless_match_cannot_be_redirected_after_lookup() {
        let (home, path, file) = headerless_file();
        let dir = path.parent().expect("messages");
        let renamed = home.path().join("moved");
        fs::rename(dir, &renamed).expect("move");
        std::os::unix::fs::symlink(&renamed, dir).expect("redirect");
        assert!(
            crate::mail::parser::read_revision(&file, crate::mail::parser::Payloads::Body).is_err()
        );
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
        assert!(
            locate_message_file(&locator, &config, &row)
                .expect("lookup")
                .is_none()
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

    #[test]
    fn synced_duplicate_invalidates_unconfirmed_cached_header_for_preview_and_full_read() {
        use crate::mail::locator::LookupMode;
        let home = TempDir::new().expect("home");
        let config = make_test_config(&home, None);
        let repo = repo_with_message(Some("imap://a/INBOX".into()));
        let row = repo.get_message(1).expect("row").expect("present");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let text = "24\nMessage-ID: <msg1@mail>\n\n";
        fs::write(dir.join("7.emlx"), text).expect("initial");
        let registry = crate::mail::CacheRegistry::new();
        let locator = EmlxLocator::new(&registry);
        let lookup = |mode| locator.locate_row(&config, &row, mode).expect("lookup");
        assert!(lookup(LookupMode::Full).is_some());
        fs::write(dir.join("8.emlx"), text).expect("sync");
        assert!(lookup(LookupMode::Quick).is_none());
        assert!(lookup(LookupMode::Full).is_none());
    }

    #[test]
    fn exact_row_in_bucket_beats_the_cached_global_id() {
        use crate::mail::locator::LookupMode;
        let home = TempDir::new().expect("home");
        let config = make_test_config(&home, None);
        let row = repo_with_message(Some("imap://a/INBOX".into()))
            .get_message(1)
            .expect("row")
            .expect("present");
        let dir = home.path().join("V10/a/INBOX.mbox");
        let hint = dir.join("Messages/10.emlx");
        let exact = dir.join("UUID/Data/0/Messages/1.emlx");
        let registry = crate::mail::CacheRegistry::new();
        let locator = EmlxLocator::new(&registry);
        let lookup = |mode| {
            locator
                .locate_row(&config, &row, mode)
                .expect("lookup")
                .map(|file| file.path().to_owned())
        };
        let write = |path: &std::path::Path, value: &str| {
            fs::create_dir_all(path.parent().expect("dir")).expect("create");
            let contents = format!("Message-ID: <msg1@mail>\n\n{value}");
            fs::write(path, format!("{}\n{contents}", contents.len())).expect("write");
        };
        write(&hint, "hint");
        assert_eq!(lookup(LookupMode::Full), Some(hint));
        write(&exact, "exact");
        assert_eq!(lookup(LookupMode::Quick).as_ref(), Some(&exact));
        assert_eq!(lookup(LookupMode::Full), Some(exact));
    }

    #[test]
    fn exact_partial_beats_global_hint_when_the_complete_file_conflicts() {
        use crate::mail::locator::LookupMode;
        let home = TempDir::new().expect("home");
        let config = make_test_config(&home, None);
        let row = repo_with_message(Some("imap://a/INBOX".into()))
            .get_message(1)
            .expect("row")
            .expect("present");
        let registry = crate::mail::CacheRegistry::new();
        let locator = EmlxLocator::new(&registry);
        let mailbox = home.path().join("V10/a/INBOX.mbox");
        for folder in ["Messages", "UUID/Data/1/2/3/Messages"] {
            let dir = mailbox.join(folder);
            fs::create_dir_all(&dir).expect("create");
            for (file, id) in [
                ("1.emlx", "other"),
                ("1.partial.emlx", "msg1"),
                ("10.emlx", "msg1"),
            ] {
                let body = format!("Message-ID: <{id}@mail>\n\n{file}");
                fs::write(dir.join(file), format!("{}\n{body}", body.len())).expect("write");
            }
            let found = locator
                .locate_row(&config, &row, LookupMode::Full)
                .expect("lookup")
                .expect("file");
            assert_eq!(found.path(), dir.join("1.partial.emlx"));
            fs::remove_dir_all(dir).expect("reset");
        }
    }
}
