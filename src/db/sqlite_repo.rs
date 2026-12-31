//! SQLite implementation of the MailRepository trait.

use crate::db::accounts::{AccountListing, AccountRow};
use crate::db::connection::open_readonly;
use crate::db::epoch::detect_epoch_offset_seconds;
use crate::db::mailboxes::{count_messages_in_mailbox, list_mailboxes};
use crate::db::messages::{
    MessageRow, SearchFilters, SubjectCriterion, count_messages_by_criterion, get_message_by_id,
    get_recipients, search_messages_by_criterion, search_page_by_criterion,
};
use crate::db::{MailRepository, MessageMetadata, MessagePage, SearchParams};
use crate::error::MailMcpError;
use rusqlite::Connection;
use std::any::Any;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// SQLite-backed mail repository.
///
/// Uses a Mutex-protected connection since rusqlite::Connection with NO_MUTEX
/// is not thread-safe for shared access.
#[derive(Debug)]
pub struct SqliteMailRepository {
    conn: Arc<Mutex<Connection>>,
    epoch_offset: i64,
}

impl SqliteMailRepository {
    /// Create a new repository from a database path.
    pub fn new(db_path: impl AsRef<Path>) -> Result<Self, MailMcpError> {
        let conn = open_readonly(db_path)?;
        let epoch_offset = detect_epoch_offset_seconds(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            epoch_offset,
        })
    }

    /// Create a new repository from an existing connection (useful for tests).
    pub fn from_connection(conn: Connection) -> Result<Self, MailMcpError> {
        let epoch_offset = detect_epoch_offset_seconds(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            epoch_offset,
        })
    }

    fn lock_connection(&self) -> Result<std::sync::MutexGuard<'_, Connection>, MailMcpError> {
        self.conn
            .lock()
            .map_err(|_| MailMcpError::Config("SQLite connection lock was poisoned".to_string()))
    }

    /// Get the detected epoch offset.
    pub fn epoch_offset(&self) -> i64 {
        self.epoch_offset
    }

    /// Get a reference to the underlying SQLite connection mutex.
    pub fn conn(&self) -> &Mutex<Connection> {
        &self.conn
    }
}

impl MailRepository for SqliteMailRepository {
    fn search_messages(&self, params: SearchParams) -> Result<Vec<MessageRow>, MailMcpError> {
        self.search_messages_matching(params, None)
    }

    fn search_messages_matching(
        &self,
        params: SearchParams,
        subject: Option<&SubjectCriterion>,
    ) -> Result<Vec<MessageRow>, MailMcpError> {
        let (criterion, filters) = resolve_criterion(&params, subject);
        let conn = self.lock_connection()?;
        search_messages_by_criterion(&conn, criterion.as_ref(), &filters)
    }

    fn search_messages_page(
        &self,
        params: SearchParams,
        subject: Option<&SubjectCriterion>,
        include_total: bool,
    ) -> Result<MessagePage, MailMcpError> {
        let (criterion, filters) = resolve_criterion(&params, subject);
        let mut conn = self.lock_connection()?;
        let (rows, total_matches) =
            search_page_by_criterion(&mut conn, criterion.as_ref(), &filters, include_total)?;
        Ok(MessagePage {
            rows,
            total_matches,
        })
    }

    fn count_messages_matching(
        &self,
        params: &SearchParams,
        subject: Option<&SubjectCriterion>,
    ) -> Result<u64, MailMcpError> {
        let (criterion, filters) = resolve_criterion(params, subject);
        let conn = self.lock_connection()?;
        count_messages_by_criterion(&conn, criterion.as_ref(), &filters)
    }

    fn get_message(&self, id: i64) -> Result<Option<MessageRow>, MailMcpError> {
        let conn = self.lock_connection()?;
        get_message_by_id(&conn, id)
    }

    fn get_recipients(&self, message_id: i64) -> Result<Vec<(String, i32)>, MailMcpError> {
        let conn = self.lock_connection()?;
        get_recipients(&conn, message_id)
    }

    fn list_mailboxes(&self) -> Result<Vec<(i64, String)>, MailMcpError> {
        let conn = self.lock_connection()?;
        list_mailboxes(&conn)
    }

    fn list_accounts(&self) -> Result<Vec<AccountRow>, MailMcpError> {
        let conn = self.lock_connection()?;
        crate::db::accounts::list_accounts(&conn)
    }

    fn count_messages_in_mailbox(&self, mailbox_id: i64) -> Result<i64, MailMcpError> {
        let conn = self.lock_connection()?;
        count_messages_in_mailbox(&conn, mailbox_id)
    }

    fn detect_epoch_offset(&self) -> Result<i64, MailMcpError> {
        Ok(self.epoch_offset)
    }

    fn address_exists(&self, address: &str) -> Result<bool, MailMcpError> {
        let conn = self.lock_connection()?;
        crate::db::messages::address_exists(&conn, address)
    }

    fn get_message_metadata(
        &self,
        message_ids: &[i64],
    ) -> Result<HashMap<i64, MessageMetadata>, MailMcpError> {
        let conn = self.lock_connection()?;
        query_metadata(&conn, message_ids)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn query_metadata(
    conn: &Connection,
    message_ids: &[i64],
) -> Result<HashMap<i64, MessageMetadata>, MailMcpError> {
    if message_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let placeholders = std::iter::repeat_n("?", message_ids.len())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        r"
            SELECT
                m.ROWID,
                sm.summary,
                COUNT(att.ROWID)
            FROM messages m
            LEFT JOIN summaries sm ON sm.ROWID = m.summary
            LEFT JOIN attachments att ON att.message = m.ROWID
            WHERE m.ROWID IN ({placeholders})
            GROUP BY m.ROWID, sm.summary
            "
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(message_ids), |row| {
        let attachment_count: i64 = row.get(2)?;
        Ok((
            row.get::<_, i64>(0)?,
            MessageMetadata {
                summary: row.get(1)?,
                attachment_count: u32::try_from(attachment_count.max(0)).unwrap_or(u32::MAX),
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
thread_local! {
    static PAGE_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

pub(crate) struct SearchRead {
    pub page: MessagePage,
    pub metadata: HashMap<i64, MessageMetadata>,
}

pub(crate) struct MessageRead {
    pub row: MessageRow,
    pub recipients: Vec<(String, i32)>,
}

impl dyn MailRepository + '_ {
    // External backends retain their public read contract. The SQLite adapter
    // owns the connection needed to group related reads in a single snapshot.
    fn sqlite_adapter(&self) -> Option<&SqliteMailRepository> {
        MailRepository::as_any(self).downcast_ref()
    }

    pub(crate) fn account_listings(
        &self,
        include_mailboxes: bool,
        allowed: impl Fn(&str) -> bool,
    ) -> Result<Vec<AccountListing>, MailMcpError> {
        if let Some(sqlite) = self.sqlite_adapter() {
            let conn = sqlite.lock_connection()?;
            return Ok(super::accounts::account_inventory(&conn)?
                .into_values()
                .filter(|listing| allowed(&listing.account.account_id))
                .collect());
        }
        let mut accounts = self
            .list_accounts()?
            .into_iter()
            .filter(|account| allowed(&account.account_id))
            .map(|account| AccountListing {
                account,
                mailboxes: Vec::new(),
            })
            .collect::<Vec<_>>();
        if include_mailboxes && !accounts.is_empty() {
            self.fill_mailboxes(&mut accounts)?;
        }
        Ok(accounts)
    }

    fn fill_mailboxes(&self, accounts: &mut [AccountListing]) -> Result<(), MailMcpError> {
        for (id, url) in self.list_mailboxes()? {
            if let Some(key) = super::accounts::mailbox_account_id(&url)
                && let Some(listing) = accounts
                    .iter_mut()
                    .find(|item| item.account.account_id == key)
            {
                listing
                    .mailboxes
                    .push((url, self.count_messages_in_mailbox(id)?));
            }
        }
        Ok(())
    }

    pub(crate) fn read_search(
        &self,
        params: SearchParams,
        subject: Option<&SubjectCriterion>,
        total: bool,
    ) -> Result<SearchRead, MailMcpError> {
        let visible = params.limit.saturating_sub(1) as usize;
        let Some(sqlite) = self.sqlite_adapter() else {
            let page = self.search_messages_page(params, subject, total)?;
            return SearchRead::hydrate(page, visible, |ids| self.get_message_metadata(ids));
        };
        let (criterion, filters) = resolve_criterion(&params, subject);
        let mut conn = sqlite.lock_connection()?;
        let tx = conn.transaction()?;
        let (rows, total_matches) =
            super::messages::select_snapshot(&tx, criterion.as_ref(), &filters, total)?;
        let result = SearchRead::hydrate(
            MessagePage {
                rows,
                total_matches,
            },
            visible,
            |ids| query_metadata(&tx, ids),
        )?;
        tx.commit()?;
        Ok(result)
    }

    pub(crate) fn message_with_recipients(
        &self,
        id: i64,
        allowed: impl FnOnce(&MessageRow) -> bool,
    ) -> Result<Option<MessageRead>, MailMcpError> {
        let Some(sqlite) = self.sqlite_adapter() else {
            let Some(row) = self.get_message(id)?.filter(allowed) else {
                return Ok(None);
            };
            return Ok(Some(MessageRead {
                row,
                recipients: self.get_recipients(id)?,
            }));
        };
        let mut conn = sqlite.lock_connection()?;
        let tx = conn.transaction()?;
        let Some(row) = get_message_by_id(&tx, id)?.filter(allowed) else {
            return Ok(None);
        };
        let recipients = get_recipients(&tx, id)?;
        tx.commit()?;
        Ok(Some(MessageRead { row, recipients }))
    }
}

impl SearchRead {
    fn hydrate(
        page: MessagePage,
        visible: usize,
        query: impl FnOnce(&[i64]) -> Result<HashMap<i64, MessageMetadata>, MailMcpError>,
    ) -> Result<Self, MailMcpError> {
        #[cfg(test)]
        if let Some(writer) = PAGE_READ.take() {
            writer();
        }
        let ids = page
            .rows
            .iter()
            .take(visible)
            .map(|row| row.rowid)
            .collect::<Vec<_>>();
        let metadata = if ids.is_empty() {
            HashMap::new()
        } else {
            query(&ids)?
        };
        Ok(Self { page, metadata })
    }
}

/// Resolve the subject criterion and the borrowed Filters for one query.
///
/// An explicit criterion supersedes the raw subject text in `params`, so a
/// literal request can never fall back to the token path.
fn resolve_criterion<'a>(
    params: &'a SearchParams,
    subject: Option<&SubjectCriterion>,
) -> (Option<SubjectCriterion>, SearchFilters<'a>) {
    let criterion = subject.cloned().or_else(|| {
        params
            .subject_query
            .as_deref()
            .map(|text| SubjectCriterion::Tokens(text.to_string()))
    });
    let filters = SearchFilters {
        date_from: params.date_from,
        date_to: params.date_to,
        sender: params.sender.as_deref(),
        participant: params.participant.as_deref(),
        account: params.account.as_deref(),
        allowed_accounts: params.allowed_accounts.as_deref(),
        mailbox: params.mailbox.as_deref(),
        limit: params.limit,
        offset: params.offset,
    };
    (criterion, filters)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_test_repo() -> (TempDir, SqliteMailRepository) {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");

        // Create a minimal valid SQLite database
        let conn = Connection::open(&db_path).unwrap();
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
            "#,
        ).unwrap();
        drop(conn);

        let repo = SqliteMailRepository::new(&db_path).unwrap();
        (temp_dir, repo)
    }

    #[test]
    fn search_and_recipients_cannot_cross_accounts_during_sync() {
        for total in [false, true] {
            let (home, repo) = make_test_repo();
            let writer = Connection::open(home.path().join("test.db")).expect("writer");
            writer
                .execute_batch(
                    "PRAGMA journal_mode=WAL;
                ALTER TABLE messages ADD COLUMN summary INTEGER;
                CREATE TABLE summaries(summary TEXT);
                CREATE TABLE attachments(message INTEGER);
                INSERT INTO mailboxes VALUES(1, 'imap://a/INBOX'), (2, 'imap://b/INBOX');
                INSERT INTO summaries VALUES('allowed'), ('other');
                INSERT INTO messages(ROWID,mailbox,summary) VALUES(7,1,1);
                INSERT INTO addresses VALUES(1,'other@mail');",
                )
                .expect("seed");
            PAGE_READ.set(Some(Box::new(move || {
                writer
                    .execute_batch(
                        "UPDATE messages SET mailbox=2, summary=2;
                 INSERT INTO recipients VALUES(7,1,0);",
                    )
                    .expect("sync")
            })));
            let reader: &dyn MailRepository = &repo;
            let params = SearchParams {
                allowed_accounts: Some(vec!["imap://a".into()]),
                limit: 2,
                ..Default::default()
            };
            let result = reader
                .read_search(params.clone(), None, total)
                .expect("search");
            assert_eq!(result.metadata[&7].summary.as_deref(), Some("allowed"));
            assert!(
                reader
                    .message_with_recipients(7, |row| row.mailbox_url
                        == result.page.rows[0].mailbox_url)
                    .expect("scoped lookup")
                    .is_none()
            );
            assert!(
                reader
                    .read_search(params, None, total)
                    .expect("next")
                    .page
                    .rows
                    .is_empty()
            );
        }
    }

    #[test]
    fn draft_subject_and_recipients_share_one_snapshot_without_message_ids() {
        let (home, repo) = make_test_repo();
        let writer = Connection::open(home.path().join("test.db")).expect("writer");
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
            INSERT INTO subjects VALUES(1,'before'),(2,'after');
            INSERT INTO addresses VALUES(1,'before@mail'),(2,'after@mail');
            INSERT INTO messages(ROWID,subject) VALUES(7,1);
            INSERT INTO recipients VALUES(7,1,0);",
            )
            .expect("seed draft");
        let reader: &dyn MailRepository = &repo;
        let draft = reader
            .message_with_recipients(7, |_| {
                writer
                    .execute_batch(
                        "UPDATE messages SET subject=2; UPDATE recipients SET address=2;",
                    )
                    .expect("edit draft");
                true
            })
            .expect("read")
            .expect("found");
        assert_eq!(draft.row.subject.as_deref(), Some("before"));
        assert_eq!(draft.recipients[0].0, "before@mail");
        let next = reader
            .message_with_recipients(7, |_| true)
            .expect("read")
            .expect("found");
        assert_eq!(next.row.subject.as_deref(), Some("after"));
        assert_eq!(next.recipients[0].0, "after@mail");
    }

    #[test]
    fn locked_query_is_retryable_even_after_opening() {
        let (home, repo) = make_test_repo();
        let writer = Connection::open(home.path().join("test.db")).expect("writer");
        repo.conn()
            .lock()
            .expect("lock")
            .busy_timeout(std::time::Duration::ZERO)
            .expect("no wait");
        writer.execute_batch("BEGIN EXCLUSIVE").expect("exclusive");
        std::assert_matches!(repo.get_message(1), Err(MailMcpError::DatabaseLocked(_)));
    }

    #[test]
    fn poisoned_connection_returns_domain_error() {
        let (_temp, repo) = make_test_repo();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = repo.conn().lock().unwrap();
            panic!("test poison");
        }));
        ::std::assert_matches!(repo.get_message(1), Err(MailMcpError::Config(_)));
    }

    #[test]
    fn repo_creation_works() {
        let (_temp, repo) = make_test_repo();
        assert_eq!(repo.epoch_offset(), 0);
    }

    #[test]
    fn search_empty_db_returns_empty() {
        let (_temp, repo) = make_test_repo();
        let results = repo.search_messages(SearchParams::default()).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn list_mailboxes_empty() {
        let (_temp, repo) = make_test_repo();
        let mailboxes = repo.list_mailboxes().unwrap();
        assert!(mailboxes.is_empty());
    }

    #[test]
    fn list_accounts_empty() {
        let (_temp, repo) = make_test_repo();
        let accounts = repo.list_accounts().unwrap();
        assert!(accounts.is_empty());
    }

    #[test]
    fn get_message_not_found() {
        let (_temp, repo) = make_test_repo();
        let msg = repo.get_message(999).unwrap();
        assert!(msg.is_none());
    }

    #[test]
    fn detect_epoch_offset_works() {
        let (_temp, repo) = make_test_repo();
        let offset = repo.detect_epoch_offset().unwrap();
        assert_eq!(offset, 0);
    }

    #[test]
    fn as_any_works() {
        let (_temp, repo) = make_test_repo();
        let any = repo.as_any();
        assert!(any.is::<SqliteMailRepository>());
    }
}
