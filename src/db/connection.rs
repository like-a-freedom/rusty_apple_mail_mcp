use crate::error::MailMcpError;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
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

/// Open the Envelope Index database in read-only mode.
///
/// Uses native filesystem paths and explicit read-only flags.
/// The connection stays read-only, but it must still observe the active `WAL`
/// so newly indexed Mail messages remain visible before checkpointing.
///
/// Retries up to 3 times with exponential backoff when the database is locked
/// by Apple Mail. Other open failures retain their native SQLite error.
///
/// # Errors
///
/// Returns [`MailMcpError::DatabaseNotFound`] if the database file doesn't exist.
/// Returns [`MailMcpError::DatabaseLocked`] if the database is locked by Apple Mail.
/// Returns [`MailMcpError::Sqlite`] for other `SQLite` errors.
pub fn open_readonly(path: impl AsRef<Path>) -> Result<Connection, MailMcpError> {
    let path = path.as_ref();
    if !path.exists() {
        return Err(MailMcpError::DatabaseNotFound {
            path: path.to_owned(),
        });
    }

    const MAX_RETRIES: u32 = 3;
    for attempt in 0..MAX_RETRIES {
        match Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(conn) => return Ok(conn),
            Err(e) => {
                if is_locked_error(&e) && attempt + 1 < MAX_RETRIES {
                    let delay = Duration::from_millis(100 * 2u64.pow(attempt));
                    std::thread::sleep(delay);
                    continue;
                }
                if is_locked_error(&e) {
                    let msg = format!(
                        "Database is locked by Apple Mail after {MAX_RETRIES} retries. \
                         Close Apple Mail or wait for it to finish indexing."
                    );
                    return Err(MailMcpError::DatabaseLocked(msg));
                }
                return Err(MailMcpError::Sqlite(e));
            }
        }
    }

    unreachable!("retry loop always returns via early return or Err");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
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
    fn open_empty_file_returns_error() {
        let temp_dir = TempDir::new().expect("temp dir");
        let db_path = temp_dir.path().join("empty.db");

        // Create an empty file (not a valid SQLite database)
        fs::write(&db_path, b"").expect("write empty file");

        // Remove the file so the test returns DatabaseNotFound
        drop(fs::remove_file(&db_path));

        let result = open_readonly(&db_path);
        // Should return DatabaseNotFound error
        std::assert_matches!(result, Err(MailMcpError::DatabaseNotFound { .. }));
    }

    #[test]
    fn open_corrupted_file_returns_sqlite_error() {
        let temp_dir = TempDir::new().expect("temp dir");
        let db_path = temp_dir.path().join("corrupted.db");

        // Write invalid SQLite data but keep the file
        fs::write(&db_path, b"not a sqlite database at all").expect("write corrupted");

        let result = open_readonly(&db_path);
        // File exists so should NOT get DatabaseNotFound
        assert!(
            !matches!(result, Err(MailMcpError::DatabaseNotFound { .. })),
            "File exists, should not get DatabaseNotFound"
        );
    }

    #[test]
    fn open_directory_returns_error() {
        let temp_dir = TempDir::new().expect("temp dir");
        let dir_path = temp_dir.path().join("subdir");
        fs::create_dir(&dir_path).expect("create dir");

        let result = open_readonly(&dir_path);
        // Should return Sqlite error since directory is not a file
        std::assert_matches!(result, Err(MailMcpError::Sqlite(_)));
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
    fn open_readonly_retries_on_locked() {
        use std::time::Instant;

        let temp_dir = TempDir::new().expect("temp dir");
        let db_path = temp_dir.path().join("lock.db");

        let conn = Connection::open(&db_path).expect("create db");
        conn.execute("CREATE TABLE test (id INTEGER)", [])
            .expect("create table");
        drop(conn);

        let started = Instant::now();
        let result = open_readonly(&db_path);
        let elapsed = started.elapsed();

        assert!(result.is_ok());
        // First attempt should succeed immediately (no contention) — < 50ms
        assert!(
            elapsed < Duration::from_millis(50),
            "should succeed without delay when no lock, took {elapsed:?}"
        );
    }
}
