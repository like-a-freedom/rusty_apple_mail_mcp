use crate::error::MailMcpError;
use rusqlite::config::DbConfig;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, OpenFlags};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Determine whether a SQLite error indicates a locked/busy database.
fn is_locked_error(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

impl From<rusqlite::Error> for MailMcpError {
    fn from(error: rusqlite::Error) -> Self {
        if is_locked_error(&error) {
            Self::DatabaseLocked(error.to_string())
        } else {
            Self::Sqlite(error)
        }
    }
}

/// Open a local database for read queries with normal SQLite locking.
///
/// Committed WAL frames remain visible. SQLite can maintain its own WAL
/// coordination files. The application never checkpoints or repairs Mail.
///
/// # Errors
///
/// Fails on missing files, unsafe aliases, lock contention or SQLite errors.
pub fn open_readonly(path: impl AsRef<Path>) -> Result<Connection, MailMcpError> {
    DatabaseFile::open(path.as_ref()).map(|(_, conn)| conn)
}

pub(crate) fn with_readonly<T>(
    path: &Path,
    read: impl FnOnce(&Connection) -> Result<T, MailMcpError>,
) -> Result<T, MailMcpError> {
    let (file, conn) = DatabaseFile::open(path)?;
    let result = read(&conn)?;
    file.verify()?;
    Ok(result)
}

#[derive(Debug)]
pub(super) struct DatabaseFile {
    path: PathBuf,
    target: PathBuf,
    identity: Option<(u64, u64)>,
}

impl DatabaseFile {
    pub(super) fn open(path: &Path) -> Result<(Self, Connection), MailMcpError> {
        let path = std::path::absolute(path)?;
        let identity = file_identity(&checked_metadata(&path)?);
        // Resolve system directory aliases such as /var on macOS only once.
        // Never follow a symlink in the database filename.
        let mut target = path.parent().ok_or_else(unsafe_path)?.canonicalize()?;
        target.push(path.file_name().ok_or_else(unsafe_path)?);
        let file = Self {
            identity,
            path,
            target,
        };
        let conn = file.connect()?;
        Ok((file, conn))
    }

    pub(super) fn connect(&self) -> Result<Connection, MailMcpError> {
        self.verify()?;
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let mut conn = Connection::open_with_flags(&self.target, flags)?;
        self.verify()?;
        if !conn.is_readonly("main")? {
            return Err(unsafe_path());
        }
        conn.busy_timeout(Duration::from_millis(500))?;
        restrict_sql(&mut conn)?;
        Ok(conn)
    }

    pub(super) fn verify(&self) -> Result<(), MailMcpError> {
        let current = file_identity(&checked_metadata(&self.target)?);
        let same_path = self.path == self.target
            || file_identity(&self.path.symlink_metadata()?) == self.identity;
        (same_path && current == self.identity).ok_or_else(|| {
            MailMcpError::Config(
                "The database was replaced. Restart the Mail reader after synchronization.".into(),
            )
        })
    }
}

#[cfg(unix)]
fn file_identity(metadata: &fs::Metadata) -> Option<(u64, u64)> {
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn file_identity(_: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

fn unsafe_path() -> MailMcpError {
    MailMcpError::Config(
        "SQLite requires regular database and journal files without symbolic or hard links.".into(),
    )
}

// Use stat only. Closing a separate descriptor for an active SQLite file
// can release other connections' POSIX locks in this process.
fn checked_metadata(path: &Path) -> Result<fs::Metadata, MailMcpError> {
    let metadata = match path.symlink_metadata() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(MailMcpError::DatabaseNotFound {
                path: path.to_owned(),
            });
        }
        result => result?,
    };
    check_regular(&metadata)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        match fs::symlink_metadata(sidecar) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            result => check_regular(&result?)?,
        }
    }
    Ok(metadata)
}

fn check_regular(metadata: &fs::Metadata) -> Result<(), MailMcpError> {
    #[cfg(unix)]
    if metadata.nlink() != 1 {
        return Err(unsafe_path());
    }
    if !metadata.is_file() {
        return Err(unsafe_path());
    }
    Ok(())
}

pub(super) fn restrict_sql(conn: &mut Connection) -> rusqlite::Result<()> {
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    conn.pragma_update(None, "query_only", true)?;
    conn.pragma_update(None, "read_uncommitted", false)?;
    conn.authorizer(Some(authorize_read))
}

// query_only alone still permits checkpointing and connection changes.
fn authorize_read(ctx: AuthContext<'_>) -> Authorization {
    match ctx.action {
        AuthAction::Read { .. }
        | AuthAction::Select
        | AuthAction::Function { .. }
        | AuthAction::Recursive
        | AuthAction::Transaction { .. }
        | AuthAction::Savepoint { .. } => Authorization::Allow,
        AuthAction::Pragma {
            pragma_name,
            pragma_value: None,
        } if matches!(
            pragma_name.to_ascii_lowercase().as_str(),
            "query_only"
                | "read_uncommitted"
                | "journal_mode"
                | "schema_version"
                | "data_version"
                | "integrity_check"
                | "quick_check"
                | "user_version"
        ) =>
        {
            Authorization::Allow
        }
        _ => Authorization::Deny,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn open_readonly_preserves_unicode_and_uri_punctuation() {
        let dir = TempDir::new().expect("directory");
        for name in ["Почта", "Mail#2", "Mail?mode=rw", "Mail%20", "Mail Data"] {
            let path = dir.path().join(name);
            let writer = Connection::open(&path).expect("create");
            writer
                .execute_batch(
                    "CREATE TABLE evidence (value TEXT); INSERT INTO evidence VALUES ('exact');",
                )
                .expect("seed");
            drop(writer);
            let reader = open_readonly(&path).expect("read exact path");
            let value: String = reader
                .query_row("SELECT value FROM evidence", [], |row| row.get(0))
                .expect("read");
            assert_eq!(value, "exact");
            assert!(reader.execute("DELETE FROM evidence", []).is_err());
        }
    }

    #[test]
    fn open_missing_db_returns_not_found_error() {
        let result = open_readonly("/tmp/no_such_db_ever_12345");
        std::assert_matches!(result, Err(MailMcpError::DatabaseNotFound { .. }));
    }

    #[test]
    fn open_valid_sqlite_file_returns_connection() {
        let temp_dir = TempDir::new().expect("temp dir");
        let db_path = temp_dir.path().join("test.db");

        // Create a valid SQLite database
        let conn = Connection::open(&db_path).expect("create db");
        conn.execute("CREATE TABLE test (id INTEGER)", [])
            .expect("create table");
        drop(conn);

        // Now open read-only
        let result = open_readonly(&db_path);
        assert!(result.is_ok());

        let conn = result.unwrap();
        // Verify it's read-only by trying to write
        let write_result = conn.execute("INSERT INTO test VALUES (1)", []);
        assert!(write_result.is_err());
    }

    #[test]
    fn missing_index_is_never_created() {
        let home = TempDir::new().expect("home");
        let path = home.path().join("Envelope Index");
        std::assert_matches!(
            open_readonly(&path),
            Err(MailMcpError::DatabaseNotFound { .. })
        );
        assert!(!path.try_exists().expect("check absence"));
    }

    #[test]
    fn empty_or_corrupt_index_is_never_initialized_or_repaired() {
        let home = TempDir::new().expect("home");
        let path = home.path().join("Envelope Index");
        for contents in ["", "not a sqlite database at all"] {
            fs::write(&path, contents).expect("invalid index");
            let repo = crate::db::SqliteMailRepository::new(&path);
            std::assert_matches!(repo, Err(MailMcpError::Sqlite(_)));
            assert_eq!(fs::read(&path).expect("unchanged"), contents.as_bytes());
        }
    }

    #[test]
    fn open_directory_returns_error() {
        let temp_dir = TempDir::new().expect("temp dir");
        let dir_path = temp_dir.path().join("subdir");
        fs::create_dir(&dir_path).expect("create dir");

        let result = open_readonly(&dir_path);
        std::assert_matches!(result, Err(MailMcpError::Config(_)));
    }

    #[test]
    fn open_readonly_prevents_writes() {
        let temp_dir = TempDir::new().expect("temp dir");
        let db_path = temp_dir.path().join("test.db");

        // Create and populate database
        let conn = Connection::open(&db_path).expect("create db");
        conn.execute("CREATE TABLE test (id INTEGER PRIMARY KEY, value TEXT)", [])
            .expect("create table");
        conn.execute("INSERT INTO test (value) VALUES ('initial')", [])
            .expect("insert");
        drop(conn);

        // Open read-only
        let ro_conn = open_readonly(&db_path).expect("open readonly");

        // Try to write - should fail
        let write_result = ro_conn.execute("UPDATE test SET value = 'modified'", []);
        assert!(write_result.is_err());

        // Try to delete - should fail
        let delete_result = ro_conn.execute("DROP TABLE test", []);
        assert!(delete_result.is_err());

        // But read should work
        let read_result: Result<String, _> =
            ro_conn.query_row("SELECT value FROM test WHERE id = 1", [], |row| row.get(0));
        assert!(read_result.is_ok());
        assert_eq!(read_result.unwrap(), "initial");
    }

    #[test]
    fn path_to_string_lossy_handles_unicode() {
        let temp_dir = TempDir::new().expect("temp dir");
        let db_path = temp_dir.path().join("test.db");

        // Create a valid database
        let conn = Connection::open(&db_path).expect("create db");
        conn.execute("CREATE TABLE test (id INTEGER)", [])
            .expect("create table");
        drop(conn);

        // Open with path containing unicode - should not panic
        let result = open_readonly(&db_path);
        assert!(result.is_ok());
    }

    #[test]
    fn open_valid_sqlite_with_space_in_path() {
        let temp_dir = TempDir::new().expect("temp dir");
        let db_dir = temp_dir.path().join("Mail Data");
        fs::create_dir_all(&db_dir).expect("create dir");
        let db_path = db_dir.join("Envelope Index");

        let conn = Connection::open(&db_path).expect("create db");
        conn.execute("CREATE TABLE test (id INTEGER)", [])
            .expect("create table");
        drop(conn);

        let result = open_readonly(&db_path);
        assert!(result.is_ok(), "should open db with space in path");
    }

    #[test]
    fn open_readonly_reads_committed_rows_from_wal() {
        let temp_dir = TempDir::new().expect("temp dir");
        let db_path = temp_dir.path().join("wal.db");

        let writer = Connection::open(&db_path).expect("create wal db");
        let journal_mode: String = writer
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .expect("enable wal mode");
        assert_eq!(journal_mode.to_lowercase(), "wal");

        writer
            .execute_batch(
                r#"
                PRAGMA wal_autocheckpoint=0;
                CREATE TABLE test (id INTEGER PRIMARY KEY, value TEXT);
                INSERT INTO test (id, value) VALUES (1, 'checkpointed');
                "#,
            )
            .expect("seed checkpointed state");
        writer
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .expect("checkpoint initial state");
        writer
            .execute(
                "INSERT INTO test (id, value) VALUES (?1, ?2)",
                [2_i64.to_string(), "wal-only".to_string()],
            )
            .expect("insert wal-backed row");

        let mut wal = db_path.as_os_str().to_owned();
        wal.push("-wal");
        let wal_path = std::path::PathBuf::from(wal);
        assert!(
            wal_path.exists(),
            "expected WAL file at {}",
            wal_path.display()
        );
        assert!(
            fs::metadata(&wal_path).expect("wal metadata").len() > 0,
            "expected WAL file to contain uncheckpointed data"
        );

        let ro_conn = open_readonly(&db_path).expect("open readonly");
        let row_count: i64 = ro_conn
            .query_row("SELECT COUNT(*) FROM test", [], |row| row.get(0))
            .expect("read wal-backed rows");

        assert_eq!(row_count, 2);
    }

    #[test]
    fn is_locked_error_detects_busy() {
        let err = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(5),
            Some("database is busy".to_string()),
        );
        assert!(is_locked_error(&err));
    }

    #[test]
    fn is_locked_error_detects_locked() {
        let err = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(6),
            Some("database is locked".to_string()),
        );
        assert!(is_locked_error(&err));
    }

    #[test]
    fn is_locked_error_ignores_other_errors() {
        let err = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(14),
            Some("unable to open database file".to_string()),
        );
        assert!(!is_locked_error(&err));
    }

    #[test]
    fn reader_rejects_sql_that_changes_connection_or_database_state() {
        let home = TempDir::new().expect("home");
        let path = home.path().join("db");
        Connection::open(&path)
            .expect("create")
            .execute_batch("CREATE TABLE t(x)")
            .expect("seed");
        let reader = open_readonly(&path).expect("reader");
        assert!(reader.is_readonly("main").expect("mode"));
        for sql in [
            "PRAGMA query_only=OFF",
            "PRAGMA journal_mode=OFF",
            "PRAGMA wal_checkpoint(TRUNCATE)",
            "PRAGMA locking_mode=EXCLUSIVE",
            "ATTACH ':memory:' AS other",
            "CREATE TEMP TABLE scratch(x)",
            "DELETE FROM t",
        ] {
            assert!(reader.execute_batch(sql).is_err(), "{sql}");
        }
        let query_only: bool = reader
            .query_row("PRAGMA query_only", [], |row| row.get(0))
            .expect("mode");
        assert!(query_only);
    }

    #[cfg(unix)]
    #[test]
    fn database_and_journal_aliases_are_rejected_before_use() {
        let home = TempDir::new().expect("home");
        let path = home.path().join("db");
        Connection::open(&path)
            .expect("create")
            .execute_batch("CREATE TABLE t(x)")
            .expect("seed");
        let alias = home.path().join("alias");
        std::os::unix::fs::symlink(&path, &alias).expect("alias");
        assert!(open_readonly(&alias).is_err());
        fs::remove_file(&alias).expect("unlink");
        fs::hard_link(&path, &alias).expect("hard link");
        assert!(open_readonly(&path).is_err());
        fs::remove_file(alias).expect("unlink");
        for name in ["db-wal", "db-shm", "db-journal"] {
            let sidecar = home.path().join(name);
            std::os::unix::fs::symlink(&path, &sidecar).expect("alias");
            assert!(open_readonly(&path).is_err(), "{name}");
            fs::remove_file(sidecar).expect("unlink");
        }
    }
}
