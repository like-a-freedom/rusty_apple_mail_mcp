//! SQLite implementation of the MailRepository trait.

use crate::db::accounts::{AccountListing, AccountRow};
use crate::db::connection::{DatabaseFile, restrict_sql};
use crate::db::epoch::IndexEpoch;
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
use std::sync::Mutex;

/// Keep the index identity and epoch between calls, without retaining WAL locks.
pub(crate) struct MailIndex {
    file: DatabaseFile,
    epoch_offset: IndexEpoch,
}

impl MailIndex {
    pub(crate) fn new(path: &Path) -> Result<Self, MailMcpError> {
        Self::open(path).map(|(index, _)| index)
    }

    fn open(path: &Path) -> Result<(Self, Connection), MailMcpError> {
        let (file, conn) = DatabaseFile::open(path)?;
        let epoch_offset = IndexEpoch::detect(&conn)?;
        file.verify()?;
        Ok((Self { file, epoch_offset }, conn))
    }

    pub(crate) fn with_reader<T>(
        &self,
        read: impl FnOnce(&dyn MailRepository) -> Result<T, MailMcpError>,
    ) -> Result<T, MailMcpError> {
        let repo = SqliteMailRepository {
            conn: Mutex::new(self.file.connect()?),
            file: None,
            // The request reader shares the observed epoch with later requests.
            epoch_offset: self.epoch_offset.clone(),
        };
        let result = read(&repo);
        drop(repo);
        self.file.verify()?;
        result
    }
}

/// SQLite-backed mail repository.
///
/// Uses a Mutex-protected connection since rusqlite::Connection with NO_MUTEX
/// is not thread-safe for shared access.
#[derive(Debug)]
pub struct SqliteMailRepository {
    conn: Mutex<Connection>,
    file: Option<DatabaseFile>,
    epoch_offset: IndexEpoch,
}

impl SqliteMailRepository {
    /// Open a read-only repository that keeps its connection until dropped.
    ///
    /// # Errors
    ///
    /// Fails if SQLite cannot open the index safely or read message dates.
    pub fn new(db_path: impl AsRef<Path>) -> Result<Self, MailMcpError> {
        let (index, conn) = MailIndex::open(db_path.as_ref())?;
        Ok(Self {
            conn: Mutex::new(conn),
            file: Some(index.file),
            epoch_offset: index.epoch_offset,
        })
    }

    /// Apply the read policy to a caller-managed connection, e.g. an in-memory fixture.
    ///
    /// # Errors
    ///
    /// Fails if SQLite cannot apply the policy or read message dates.
    pub fn from_connection(mut conn: Connection) -> Result<Self, MailMcpError> {
        restrict_sql(&mut conn)?;
        let epoch_offset = IndexEpoch::detect(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            file: None,
            epoch_offset,
        })
    }

    fn read<T>(
        &self,
        query: impl FnOnce(&mut Connection) -> Result<T, MailMcpError>,
    ) -> Result<T, MailMcpError> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| MailMcpError::Config("SQLite connection lock was poisoned".to_string()))?;
        let Some(file) = &self.file else {
            return query(&mut conn);
        };
        if conn.path() == Some("") {
            return Err(MailMcpError::Config(
                "Index reader is closed. Restart the Mail reader.".into(),
            ));
        }
        verify_reader(file, &mut conn)?;
        let result = query(&mut conn);
        verify_reader(file, &mut conn)?;
        result
    }

    /// Get the detected epoch offset.
    pub fn epoch_offset(&self) -> i64 {
        self.epoch_offset.estimate()
    }

    /// Get a reference to the underlying SQLite connection mutex.
    pub fn conn(&self) -> &Mutex<Connection> {
        &self.conn
    }
}

fn verify_reader(file: &DatabaseFile, conn: &mut Connection) -> Result<(), MailMcpError> {
    if let Err(error) = file.verify() {
        // The public conn() API requires a Connection even after detaching
        // the stale file. Leave an isolated, query-only in-memory handle.
        *conn = Connection::open_in_memory()?;
        restrict_sql(conn)?;
        return Err(error);
    }
    Ok(())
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
        let (criterion, filters) = resolve_criterion(&params, subject, &self.epoch_offset);
        self.read(|conn| search_messages_by_criterion(conn, criterion.as_ref(), &filters))
    }

    fn search_messages_page(
        &self,
        params: SearchParams,
        subject: Option<&SubjectCriterion>,
        include_total: bool,
    ) -> Result<MessagePage, MailMcpError> {
        let (criterion, filters) = resolve_criterion(&params, subject, &self.epoch_offset);
        let (rows, total_matches) = self.read(|conn| {
            search_page_by_criterion(conn, criterion.as_ref(), &filters, include_total)
        })?;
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
        let (criterion, filters) = resolve_criterion(params, subject, &self.epoch_offset);
        self.read(|conn| count_messages_by_criterion(conn, criterion.as_ref(), &filters))
    }

    fn get_message(&self, id: i64) -> Result<Option<MessageRow>, MailMcpError> {
        self.read(|conn| get_message_by_id(conn, id))
    }

    fn get_recipients(&self, message_id: i64) -> Result<Vec<(String, i32)>, MailMcpError> {
        self.read(|conn| get_recipients(conn, message_id))
    }

    fn list_mailboxes(&self) -> Result<Vec<(i64, String)>, MailMcpError> {
        self.read(|conn| list_mailboxes(conn))
    }

    fn list_accounts(&self) -> Result<Vec<AccountRow>, MailMcpError> {
        self.read(|conn| crate::db::accounts::list_accounts(conn))
    }

    fn count_messages_in_mailbox(&self, mailbox_id: i64) -> Result<i64, MailMcpError> {
        self.read(|conn| count_messages_in_mailbox(conn, mailbox_id))
    }

    fn detect_epoch_offset(&self) -> Result<i64, MailMcpError> {
        match self.epoch_offset.cached() {
            Some(offset) => Ok(offset),
            None => self.read(|conn| self.epoch_offset.observe(conn)),
        }
    }

    fn address_exists(&self, address: &str) -> Result<bool, MailMcpError> {
        self.read(|conn| crate::db::messages::address_exists(conn, address))
    }

    fn get_message_metadata(
        &self,
        message_ids: &[i64],
    ) -> Result<HashMap<i64, MessageMetadata>, MailMcpError> {
        self.read(|conn| query_metadata(conn, message_ids))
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
    pub epoch: i64,
    pub page: MessagePage,
    pub metadata: HashMap<i64, MessageMetadata>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Recipients {
    Include,
    Omit,
}

pub(crate) struct MessageRead {
    pub epoch: i64,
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
            return Ok(sqlite
                .read(|conn| super::accounts::account_inventory(conn))?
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
            let epoch = dates_for(&page.rows, || self.detect_epoch_offset())?;
            return SearchRead::hydrate(page, visible, epoch, |ids| self.get_message_metadata(ids));
        };
        let (criterion, mut filters) = resolve_criterion(&params, subject, &sqlite.epoch_offset);
        sqlite.read(|conn| {
            let tx = conn.transaction()?;
            if filters.date_from.is_some() || filters.date_to.is_some() {
                filters.epoch = Some(sqlite.epoch_offset.observe(&tx)?);
            }
            let (rows, total_matches) =
                super::messages::select_snapshot(&tx, criterion.as_ref(), &filters, total)?;
            let epoch = match filters.epoch {
                Some(offset) => offset,
                None => dates_for(&rows, || sqlite.epoch_offset.observe(&tx))?,
            };
            let page = MessagePage {
                rows,
                total_matches,
            };
            let result = SearchRead::hydrate(page, visible, epoch, |ids| query_metadata(&tx, ids))?;
            tx.commit()?;
            Ok(result)
        })
    }

    pub(crate) fn read_message(
        &self,
        id: i64,
        mode: Recipients,
        allowed: impl FnOnce(&MessageRow) -> bool,
    ) -> Result<Option<MessageRead>, MailMcpError> {
        let Some(sqlite) = self.sqlite_adapter() else {
            let Some(row) = self.get_message(id)?.filter(allowed) else {
                return Ok(None);
            };
            return MessageRead::load(
                row,
                mode,
                || self.detect_epoch_offset(),
                || self.get_recipients(id),
            )
            .map(Some);
        };
        sqlite.read(|conn| {
            let tx = conn.transaction()?;
            let Some(row) = get_message_by_id(&tx, id)?.filter(allowed) else {
                return Ok(None);
            };
            let read = MessageRead::load(
                row,
                mode,
                || sqlite.epoch_offset.observe(&tx),
                || get_recipients(&tx, id),
            )?;
            tx.commit()?;
            Ok(Some(read))
        })
    }
}

impl MessageRead {
    fn load(
        row: MessageRow,
        mode: Recipients,
        detect: impl FnOnce() -> Result<i64, MailMcpError>,
        load_recipients: impl FnOnce() -> Result<Vec<(String, i32)>, MailMcpError>,
    ) -> Result<Self, MailMcpError> {
        let epoch = dates_for(std::slice::from_ref(&row), detect)?;
        let recipients = match mode {
            Recipients::Include => load_recipients()?,
            Recipients::Omit => Vec::new(),
        };
        Ok(Self {
            row,
            recipients,
            epoch,
        })
    }
}

fn dates_for(
    rows: &[MessageRow],
    detect: impl FnOnce() -> Result<i64, MailMcpError>,
) -> Result<i64, MailMcpError> {
    if rows.iter().any(MessageRow::has_dates) {
        detect()
    } else {
        Ok(0)
    }
}

impl SearchRead {
    fn hydrate(
        page: MessagePage,
        visible: usize,
        epoch: i64,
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
        Ok(Self {
            page,
            metadata,
            epoch,
        })
    }
}

/// Resolve the subject criterion and the borrowed Filters for one query.
///
/// An explicit criterion supersedes the raw subject text in `params`, so a
/// literal request can never fall back to the token path.
fn resolve_criterion<'a>(
    params: &'a SearchParams,
    subject: Option<&SubjectCriterion>,
    epoch: &IndexEpoch,
) -> (Option<SubjectCriterion>, SearchFilters<'a>) {
    let criterion = subject.cloned().or_else(|| {
        params
            .subject_query
            .as_deref()
            .map(|text| SubjectCriterion::Tokens(text.to_string()))
    });
    let filters = SearchFilters {
        epoch: epoch.cached(),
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
                    .read_message(7, Recipients::Include, |row| row.mailbox_url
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
            .read_message(7, Recipients::Include, |_| {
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
            .read_message(7, Recipients::Include, |_| true)
            .expect("read")
            .expect("found");
        assert_eq!(next.row.subject.as_deref(), Some("after"));
        assert_eq!(next.recipients[0].0, "after@mail");
    }

    #[cfg(unix)]
    #[test]
    fn reader_rejects_replaced_index_before_or_during_a_snapshot() {
        let (home, repo) = make_test_repo();
        let db = home.path().join("test.db");
        Connection::open(&db)
            .expect("writer")
            .execute_batch("INSERT INTO messages(ROWID) VALUES (7)")
            .expect("seed");
        let replacement = home.path().join("replacement");
        Connection::open(&replacement)
            .expect("replacement")
            .execute_batch("CREATE TABLE messages(date_received, date_sent)")
            .expect("schema");
        let reader: &dyn MailRepository = &repo;
        let result = reader.read_message(7, Recipients::Include, |_| {
            std::fs::rename(&replacement, &db).expect("replace");
            true
        });
        assert!(result.is_err(), "snapshot survived index replacement");
        assert!(repo.get_message(7).is_err(), "stale handle reused");
        assert!(SqliteMailRepository::new(&db).is_ok());
    }

    fn assert_draft_versions(repo: &dyn MailRepository, start: &std::sync::Barrier) {
        start.wait();
        for _ in 0..64 {
            let draft = repo
                .read_message(7, Recipients::Include, |_| true)
                .expect("snapshot")
                .expect("draft");
            assert_eq!(draft.recipients.len(), 1);
            assert_eq!(
                draft.row.subject.as_deref(),
                Some(draft.recipients[0].0.as_str())
            );
        }
    }

    fn edit_draft(writer: &Connection, start: &std::sync::Barrier) {
        start.wait();
        for revision in 0..64 {
            let id = (revision % 2) + 1;
            writer
                .execute_batch("BEGIN IMMEDIATE")
                .expect("writer lock");
            writer
                .execute("UPDATE messages SET subject=?1", [id])
                .expect("subject");
            std::thread::yield_now();
            writer
                .execute("UPDATE recipients SET address=?1", [id])
                .expect("recipient");
            writer.execute_batch("COMMIT").expect("publish");
        }
    }

    #[test]
    fn concurrent_wal_readers_keep_drafts_consistent_and_release_checkpoints() {
        let (home, repo) = make_test_repo();
        let db = home.path().join("test.db");
        let writer = Connection::open(&db).expect("writer");
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
             PRAGMA wal_autocheckpoint=4;
             INSERT INTO subjects VALUES(1,'one'),(2,'two');
             INSERT INTO addresses VALUES(1,'one'),(2,'two');
             INSERT INTO messages(ROWID,subject) VALUES(7,1);
             INSERT INTO recipients VALUES(7,1,0);",
            )
            .expect("seed draft");
        let other = SqliteMailRepository::new(&db).expect("independent connection");
        let start = std::sync::Barrier::new(5);
        std::thread::scope(|scope| {
            for reader in [&repo, &other, &repo, &other] {
                scope.spawn(|| assert_draft_versions(reader, &start));
            }
            edit_draft(&writer, &start);
        });
        let busy: i64 = writer
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
            .expect("checkpoint");
        assert_eq!(busy, 0);
        let integrity: String = writer
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .expect("check");
        assert_eq!(integrity, "ok");
    }

    #[test]
    fn failed_metadata_read_releases_rollback_lock_before_returning() {
        let (home, repo) = make_test_repo();
        let writer = Connection::open(home.path().join("test.db")).expect("writer");
        writer
            .busy_timeout(std::time::Duration::ZERO)
            .expect("no wait");
        writer
            .execute_batch("PRAGMA journal_mode=DELETE; INSERT INTO messages(ROWID) VALUES(7)")
            .expect("seed");
        let reader: &dyn MailRepository = &repo;
        let params = SearchParams {
            limit: 2,
            ..Default::default()
        };
        // This fixture deliberately omits summaries and attachments.
        assert!(reader.read_search(params, None, true).is_err());
        writer
            .execute_batch("BEGIN EXCLUSIVE; DELETE FROM messages; COMMIT")
            .expect("lock released");
        assert!(repo.get_message(7).expect("fresh read").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn replaced_wal_directory_releases_old_reader_and_requires_restart() {
        let (home, initial) = make_test_repo();
        drop(initial);
        let writer = Connection::open(home.path().join("test.db")).expect("writer");
        writer
            .busy_timeout(std::time::Duration::ZERO)
            .expect("no wait");
        writer
            .execute_batch("PRAGMA journal_mode=WAL; INSERT INTO messages(ROWID) VALUES(7)")
            .expect("seed WAL");
        let (other, _repo) = make_test_repo();
        let base = TempDir::new().expect("root");
        let live = base.path().join("Live");
        std::os::unix::fs::symlink(home.path(), &live).expect("original");
        let reader = SqliteMailRepository::new(live.join("test.db")).expect("reader");
        assert!(reader.get_message(7).expect("read").is_some());
        assert!(writer.execute_batch("PRAGMA journal_mode=DELETE").is_err());
        std::fs::remove_file(&live).expect("unlink");
        std::os::unix::fs::symlink(other.path(), &live).expect("replacement");
        assert!(reader.get_message(7).is_err());
        writer
            .execute_batch("PRAGMA journal_mode=DELETE")
            .expect("old WAL released");
        std::fs::remove_file(&live).expect("unlink");
        std::os::unix::fs::symlink(home.path(), &live).expect("restore");
        assert!(reader.get_message(7).is_err(), "stale session resumed");
        assert!(
            SqliteMailRepository::new(live.join("test.db"))
                .expect("restart")
                .get_message(7)
                .expect("read")
                .is_some()
        );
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

    #[test]
    fn search_keeps_the_epoch_of_its_snapshot_when_new_dates_sync() {
        use crate::server::tools::search_index;
        let (home, repo) = make_test_repo();
        let writer = Connection::open(home.path().join("test.db")).expect("writer");
        writer.execute_batch("PRAGMA journal_mode=WAL;
            ALTER TABLE messages ADD COLUMN summary INTEGER;
            CREATE TABLE summaries(summary TEXT);
            CREATE TABLE attachments(message INTEGER);
            INSERT INTO mailboxes VALUES(1,'imap://a/INBOX');
            INSERT INTO messages(ROWID,mailbox,date_received,date_sent) VALUES(7,1,1104537600,1104537600);").expect("old message");
        PAGE_READ.set(Some(Box::new(move || {
            writer.execute_batch("INSERT INTO messages(ROWID,mailbox,date_received,date_sent) VALUES(8,1,1726358400,1726358400);").expect("sync");
        })));
        let db = home.path().join("V10/MailData");
        std::fs::create_dir_all(&db).expect("dir");
        std::fs::write(db.join("Envelope Index"), "").expect("file");
        let config = crate::config::MailConfig::new(
            home.path().to_owned(),
            "V10".into(),
            None,
            HashMap::new(),
            None,
        )
        .expect("config");
        let registry = crate::mail::CacheRegistry::new();
        let locator = crate::mail::EmlxLocator::new(&registry);
        let params = serde_json::from_value(
            serde_json::json!({"date_from":"2036-01-02","date_to":"2036-01-02"}),
        )
        .expect("params");
        let page = search_index(&config, &repo, &locator, params).expect("page");
        assert_eq!(
            serde_json::to_value(page).expect("serialize")["messages"][0]["date_sent"],
            "2036-01-02T00:00Z"
        );
        assert_eq!(repo.detect_epoch_offset().expect("next read"), 0);
    }
}
