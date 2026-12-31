//! Message search and lookup queries for the Apple Mail Envelope Index database.
//!
//! Apple Mail storage can vary by version. This module therefore detects whether
//! timestamps look like Unix epoch values or `CoreData` epoch values and converts
//! date filters accordingly.

use rusqlite::{Connection, Row, params, types::ValueRef};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::error::MailMcpError;

use super::epoch::detect_epoch_offset_seconds;

/// Raw database row from the messages index, before domain mapping.
#[derive(Debug, Clone)]
pub struct MessageRow {
    /// Stable internal row identifier.
    pub rowid: i64,
    /// Subject text from the `subjects` table, when present.
    pub subject: Option<String>,
    /// Normalized sender email address, when present.
    pub sender: Option<String>,
    /// Full mailbox URL from the `mailboxes` table.
    pub mailbox_url: Option<String>,
    /// Sent timestamp in the database's native epoch.
    pub date_sent: Option<i64>,
    /// Received timestamp in the database's native epoch.
    pub date_received: Option<i64>,
    /// Message-ID value from the message row, normalized to string.
    pub message_id: Option<String>,
    /// Global message row ID used by `message_global_data`.
    pub global_message_id: Option<i64>,
    /// Canonical `Message-ID` header if present in `message_global_data`.
    pub message_id_header: Option<String>,
}

impl MessageRow {
    pub(crate) fn has_dates(&self) -> bool {
        self.date_received.is_some() || self.date_sent.is_some()
    }
}

fn read_optional_string(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(None),
        ValueRef::Text(value) => Ok(Some(String::from_utf8_lossy(value).into_owned())),
        ValueRef::Integer(value) => Ok(Some(value.to_string())),
        ValueRef::Real(value) => Ok(Some(value.to_string())),
        ValueRef::Blob(_) => Err(rusqlite::Error::InvalidColumnType(
            index,
            row.as_ref()
                .column_name(index)
                .unwrap_or("unknown")
                .to_string(),
            rusqlite::types::Type::Blob,
        )),
    }
}

/// Escape a substring for one pass through SQLite LIKE.
fn escape_like(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// How `subject_query` is matched against the stored subject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubjectMatch {
    /// Split the query into tokens; punctuation and spacing are ignored.
    #[default]
    Tokens,
    /// Match the whole query as one literal, ASCII case-insensitive substring.
    Literal,
}

/// A validated subject criterion handed to the query layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubjectCriterion {
    /// Tokenized text; every token must appear in the subject.
    Tokens(String),
    /// One literal substring, matched exactly as stored text.
    Literal(String),
}

impl SubjectCriterion {
    /// Build a criterion from a match mode and the raw query text.
    ///
    /// `Tokens` with no text keeps the historical "no subject filter" behavior.
    ///
    /// # Errors
    ///
    /// Returns [`MailMcpError::Validation`] when `Literal` is requested without
    /// a non-blank `subject_query`, so a literal search can never silently
    /// degrade into a token search.
    pub fn try_new(
        match_mode: SubjectMatch,
        text: Option<&str>,
    ) -> Result<Option<Self>, MailMcpError> {
        match match_mode {
            SubjectMatch::Tokens => Ok(text.map(|value| Self::Tokens(value.to_string()))),
            SubjectMatch::Literal => {
                let value = text.unwrap_or_default();
                if value.trim().is_empty() {
                    return Err(MailMcpError::Validation(
                        "subject_match \"literal\" requires a non-blank subject_query.".to_string(),
                    ));
                }
                Ok(Some(Self::Literal(value.to_string())))
            }
        }
    }
}

/// Split a subject query into searchable alphanumeric tokens.
#[must_use]
pub fn tokenize(input: &str) -> Vec<String> {
    input
        .split(|c: char| !c.is_alphanumeric())
        .map(str::trim)
        .filter(|token| token.len() >= 3)
        .map(str::to_owned)
        .collect()
}

/// Resolved Filters and Page bounds for a message search.
///
/// Grouping them keeps the query arity small and lets the same values feed the
/// Page query and any later count query.
#[derive(Debug, Clone, Default)]
pub struct SearchFilters<'a> {
    /// Share the reader's date convention between selection and presentation.
    pub(super) epoch: Option<i64>,
    /// Inclusive lower bound on the receive date, in Unix seconds.
    pub date_from: Option<i64>,
    /// Inclusive upper bound on the receive date, in Unix seconds.
    pub date_to: Option<i64>,
    /// Exact sender address.
    pub sender: Option<&'a str>,
    /// Exact recipient (To/CC) address.
    pub participant: Option<&'a str>,
    /// Exact account filter (`<scheme>://<uuid>`).
    pub account: Option<&'a str>,
    /// Startup Scope: allowed account URL prefixes.
    pub allowed_accounts: Option<&'a [String]>,
    /// Mailbox URL substring.
    pub mailbox: Option<&'a str>,
    /// Maximum rows to return.
    pub limit: u32,
    /// Rows to skip.
    pub offset: u32,
}

/// Search messages by subject, sender, date range, participant, account, and mailbox.
///
/// All filters are optional and combined with AND logic.
/// Results are ordered by `date_received` descending and limited by `limit`/`offset`.
///
/// # Errors
///
/// Returns [`MailMcpError::Sqlite`] if the query fails.
#[allow(clippy::too_many_arguments)]
pub fn search_messages(
    conn: &Connection,
    subject_query: Option<&str>,
    date_from: Option<i64>,
    date_to: Option<i64>,
    sender: Option<&str>,
    participant: Option<&str>,
    account: Option<&str>,
    allowed_accounts: Option<&[String]>,
    mailbox: Option<&str>,
    limit: u32,
    offset: u32,
) -> Result<Vec<MessageRow>, MailMcpError> {
    let subject = subject_query.map(|text| SubjectCriterion::Tokens(text.to_string()));
    let filters = SearchFilters {
        epoch: None,
        date_from,
        date_to,
        sender,
        participant,
        account,
        allowed_accounts,
        mailbox,
        limit,
        offset,
    };
    search_messages_by_criterion(conn, subject.as_ref(), &filters)
}

/// The SQL predicate and bound values shared by the Page query and the count.
struct SearchPredicate {
    where_clause: String,
    params: Vec<Box<dyn rusqlite::ToSql>>,
}

/// Build the WHERE clause every search query must use.
///
/// The Page query and the exact count both call this, so the two can never
/// disagree about which rows are eligible.
fn build_search_predicate(
    conn: &Connection,
    subject: Option<&SubjectCriterion>,
    filters: &SearchFilters<'_>,
) -> Result<SearchPredicate, MailMcpError> {
    let SearchFilters {
        date_from,
        date_to,
        sender,
        participant,
        account,
        allowed_accounts,
        mailbox,
        ..
    } = *filters;
    let epoch_offset = if date_from.is_some() || date_to.is_some() {
        match filters.epoch {
            Some(epoch) => epoch,
            None => detect_epoch_offset_seconds(conn)?,
        }
    } else {
        0
    };

    let mut conditions: Vec<String> = Vec::new();
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

    if let Some(subject) = subject {
        match subject {
            SubjectCriterion::Tokens(text) => {
                let tokens = tokenize(text);
                if tokens.is_empty() {
                    conditions.push("s.subject LIKE ? ESCAPE '\\'".to_string());
                    params.push(Box::new(format!("%{}%", escape_like(text))));
                } else {
                    let mut sorted_tokens = tokens;
                    sorted_tokens.sort_by_key(|token| std::cmp::Reverse(token.len()));
                    sorted_tokens.truncate(5);

                    for token in &sorted_tokens {
                        conditions.push("s.subject LIKE ? ESCAPE '\\'".to_string());
                        params.push(Box::new(format!("%{}%", escape_like(token))));
                    }
                }
            }
            SubjectCriterion::Literal(text) => {
                conditions.push("s.subject LIKE ? ESCAPE '\\'".to_string());
                params.push(Box::new(format!("%{}%", escape_like(text))));
            }
        }
    }

    if let Some(from) = date_from {
        conditions.push("m.date_received >= ?".to_string());
        params.push(Box::new(from.saturating_sub(epoch_offset)));
    }

    if let Some(to) = date_to {
        conditions.push("m.date_received <= ?".to_string());
        params.push(Box::new(to.saturating_sub(epoch_offset)));
    }

    if let Some(sender_addr) = sender {
        conditions.push("a.address = ?".to_string());
        params.push(Box::new(sender_addr.to_string()));
    }

    if let Some(participant_addr) = participant {
        conditions.push(
            "EXISTS (SELECT 1 FROM recipients r JOIN addresses ra ON ra.ROWID = r.address WHERE r.message = m.ROWID AND r.type IN (0, 1) AND ra.address = ?)".to_string(),
        );
        params.push(Box::new(participant_addr.to_string()));
    }

    if let Some(account_id) = account {
        conditions.push("instr(mb.url, ?) = 1".to_string());
        params.push(Box::new(format!("{account_id}/")));
    }
    if let Some(account_ids) = allowed_accounts {
        if account_ids.is_empty() {
            conditions.push("1 = 0".to_string());
        } else {
            let clauses = std::iter::repeat_n("instr(mb.url, ?) = 1", account_ids.len())
                .collect::<Vec<_>>()
                .join(" OR ");
            conditions.push(format!("({clauses})"));
            for id in account_ids {
                params.push(Box::new(format!("{id}/")));
            }
        }
    }

    if let Some(mailbox_filter) = mailbox {
        conditions.push("mb.url LIKE ? ESCAPE '\\'".to_string());
        params.push(Box::new(format!("%{}%", escape_like(mailbox_filter))));
    }

    let where_clause = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };

    Ok(SearchPredicate {
        where_clause,
        params,
    })
}

/// Search messages with an explicit [`SubjectCriterion`] instead of raw text.
///
/// `Literal` binds one `%`-wrapped, fully escaped LIKE pattern; `Tokens` keeps
/// the historical tokenize-and-AND path.
///
/// # Errors
///
/// Returns [`MailMcpError::Sqlite`] if the query fails.
pub fn search_messages_by_criterion(
    conn: &Connection,
    subject: Option<&SubjectCriterion>,
    filters: &SearchFilters<'_>,
) -> Result<Vec<MessageRow>, MailMcpError> {
    let predicate = build_search_predicate(conn, subject, filters)?;
    select_page(conn, predicate, filters)
}

const MESSAGE_SELECT: &str = r"
        SELECT
            m.ROWID,
            s.subject,
            a.address,
            mb.url,
            m.date_sent,
            m.date_received,
            m.message_id,
            m.global_message_id,
            mgd.message_id_header
        FROM messages m
        LEFT JOIN subjects s ON m.subject = s.ROWID
        LEFT JOIN addresses a ON m.sender = a.ROWID
        LEFT JOIN mailboxes mb ON m.mailbox = mb.ROWID
        LEFT JOIN message_global_data mgd ON mgd.ROWID = m.global_message_id
";

fn read_message(row: &Row<'_>) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        rowid: row.get(0)?,
        subject: row.get(1)?,
        sender: row.get(2)?,
        mailbox_url: row.get(3)?,
        date_sent: row.get(4)?,
        date_received: row.get(5)?,
        message_id: read_optional_string(row, 6)?,
        global_message_id: row.get(7)?,
        message_id_header: read_optional_string(row, 8)?,
    })
}

fn select_page(
    conn: &Connection,
    predicate: SearchPredicate,
    filters: &SearchFilters<'_>,
) -> Result<Vec<MessageRow>, MailMcpError> {
    let SearchPredicate {
        where_clause,
        mut params,
    } = predicate;
    let sql = format!(
        r#"
        {MESSAGE_SELECT}
        {where_clause}
        ORDER BY m.date_received DESC, m.ROWID DESC LIMIT ? OFFSET ?
        "#
    );

    params.push(Box::new(filters.limit));
    params.push(Box::new(filters.offset));

    let param_refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(AsRef::as_ref).collect();

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(param_refs.as_slice(), read_message)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Count the rows a Page would traverse, ignoring its limit and offset.
///
/// The count uses the same predicate builder as [`search_messages_by_criterion`],
/// so the two cannot disagree. Duplicate RFC `Message-ID` headers still count as
/// separate index rows; no deduplication happens here.
///
/// # Errors
///
/// Returns [`MailMcpError::Sqlite`] if the query fails.
pub fn count_messages_by_criterion(
    conn: &Connection,
    subject: Option<&SubjectCriterion>,
    filters: &SearchFilters<'_>,
) -> Result<u64, MailMcpError> {
    let predicate = build_search_predicate(conn, subject, filters)?;
    count_rows(conn, &predicate)
}

fn count_rows(conn: &Connection, predicate: &SearchPredicate) -> Result<u64, MailMcpError> {
    let SearchPredicate {
        where_clause,
        params,
    } = predicate;
    let sql = format!(
        r#"
        SELECT COUNT(*)
        FROM messages m
        LEFT JOIN subjects s ON m.subject = s.ROWID
        LEFT JOIN addresses a ON m.sender = a.ROWID
        LEFT JOIN mailboxes mb ON m.mailbox = mb.ROWID
        {where_clause}
        "#
    );

    let param_refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(AsRef::as_ref).collect();
    let count: i64 = conn
        .prepare(&sql)?
        .query_row(param_refs.as_slice(), |row| row.get(0))?;

    Ok(u64::try_from(count).unwrap_or(0))
}

/// Run a Page query, optionally with an exact Corpus count, in one snapshot.
///
/// When `include_total` is true the count and the lookahead rows run inside one
/// deferred read transaction, so a writer that commits between them cannot make
/// the two describe different snapshots. The transaction closes before metadata
/// hydration, so the connection lock is released early.
///
/// # Errors
///
/// Returns [`MailMcpError::Sqlite`] if a statement or the transaction fails.
pub fn search_page_by_criterion(
    conn: &mut Connection,
    subject: Option<&SubjectCriterion>,
    filters: &SearchFilters<'_>,
    include_total: bool,
) -> Result<(Vec<MessageRow>, Option<u64>), MailMcpError> {
    if !include_total {
        let rows = search_messages_by_criterion(conn, subject, filters)?;
        return Ok((rows, None));
    }

    let tx = conn.transaction()?;
    let result = select_snapshot(&tx, subject, filters, true)?;
    tx.commit()?;
    Ok(result)
}

pub(super) fn select_snapshot(
    tx: &rusqlite::Transaction<'_>,
    subject: Option<&SubjectCriterion>,
    filters: &SearchFilters<'_>,
    include_total: bool,
) -> Result<(Vec<MessageRow>, Option<u64>), MailMcpError> {
    let predicate = build_search_predicate(tx, subject, filters)?;
    let total = include_total
        .then(|| count_rows(tx, &predicate))
        .transpose()?;
    #[cfg(test)]
    if include_total && let Some(callback) = COUNT_CHECKPOINT.take() {
        callback();
    }
    Ok((select_page(tx, predicate, filters)?, total))
}

#[cfg(test)]
thread_local! {
    static COUNT_CHECKPOINT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

/// Returns `true` if the given email address exists in the normalized address table.
///
/// # Errors
///
/// Returns [`MailMcpError::Sqlite`] if the query fails.
pub fn address_exists(conn: &Connection, address: &str) -> Result<bool, MailMcpError> {
    let exists = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM addresses WHERE address = ?)",
        params![address],
        |row| row.get::<_, i64>(0),
    )?;
    Ok(exists != 0)
}

/// Get a single message by row ID.
///
/// # Errors
///
/// Returns [`MailMcpError::Sqlite`] if the query fails.
pub fn get_message_by_id(conn: &Connection, id: i64) -> Result<Option<MessageRow>, MailMcpError> {
    use rusqlite::OptionalExtension;
    let sql = format!("{MESSAGE_SELECT} WHERE m.ROWID = ?");
    Ok(conn.query_row(&sql, params![id], read_message).optional()?)
}

/// Get recipients for a message.
///
/// Returns `(address, type)` pairs where `type` is Apple Mail's recipient type code.
///
/// # Errors
///
/// Returns [`MailMcpError::Sqlite`] if the query fails.
pub fn get_recipients(
    conn: &Connection,
    message_id: i64,
) -> Result<Vec<(String, i32)>, MailMcpError> {
    let mut stmt = conn.prepare(
        r#"
        SELECT a.address, r.type
        FROM recipients r
        JOIN addresses a ON r.address = a.ROWID
        WHERE r.message = ?
        ORDER BY r.type, a.address
        "#,
    )?;

    let rows = stmt.query_map(params![message_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i32>(1)?))
    })?;

    let mut results = Vec::new();
    for row in rows {
        results.push(row?);
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::db::{
        COREDATA_EPOCH_OFFSET, count_messages_in_mailbox, list_accounts, list_mailboxes,
    };

    pub fn make_test_db() -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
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

            INSERT INTO subjects VALUES (1, 'Q3 Review'), (2, 'Budget Planning');
            INSERT INTO addresses VALUES (1, 'alice@example.com'), (2, 'bob@example.com');
            INSERT INTO sender_addresses VALUES (1, 1);
            INSERT INTO mailboxes VALUES (1, 'imap://alice@mail.example.com/INBOX');

            INSERT INTO message_global_data VALUES (10, 111, '<msg1@mail>');
            INSERT INTO message_global_data VALUES (20, 222, '<msg2@mail>');
            INSERT INTO messages VALUES (1, 1, 1, 1, 748051200, 748051200, '<msg1@mail>', 10);
            INSERT INTO messages VALUES (2, 2, 1, 1, 766627200, 766627200, '<msg2@mail>', 20);

            INSERT INTO recipients VALUES (1, 2, 1), (2, 2, 1);
            "#,
        )
        .expect("seed test schema");
        conn
    }

    fn make_direct_sender_test_db() -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(
            r#"
            CREATE TABLE subjects (ROWID INTEGER PRIMARY KEY, subject TEXT);
            CREATE TABLE addresses (ROWID INTEGER PRIMARY KEY, address TEXT);
            CREATE TABLE sender_addresses (sender INTEGER PRIMARY KEY, address INTEGER REFERENCES addresses);
            CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
            CREATE TABLE messages (
                ROWID INTEGER PRIMARY KEY,
                subject INTEGER REFERENCES subjects,
                sender INTEGER REFERENCES addresses,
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

            INSERT INTO subjects VALUES (1, 'Direct sender');
            INSERT INTO addresses VALUES (7, 'direct@example.com');
            INSERT INTO mailboxes VALUES (1, 'imap://direct-account/INBOX');
            INSERT INTO message_global_data VALUES (10, 111, '<direct@mail>');
            INSERT INTO messages VALUES (1, 1, 7, 1, 0, 0, '<direct@mail>', 10);
            "#,
        )
        .expect("seed direct sender schema");
        conn
    }

    fn make_hyphenated_test_db() -> Connection {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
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

            INSERT INTO subjects VALUES (1, 'ABC Project || Status Report');
            INSERT INTO subjects VALUES (2, 'ABC Project Update');
            INSERT INTO subjects VALUES (3, 'Other Project');
            INSERT INTO addresses VALUES (1, 'alice@example.com');
            INSERT INTO sender_addresses VALUES (1, 1);
            INSERT INTO mailboxes VALUES (1, 'imap://test/INBOX');
            INSERT INTO message_global_data VALUES (10, 111, '<msg1@mail>');
            INSERT INTO message_global_data VALUES (20, 222, '<msg2@mail>');
            INSERT INTO messages VALUES (1, 1, 1, 1, 0, 0, '<msg1@mail>', 10);
            INSERT INTO messages VALUES (2, 2, 1, 1, 0, 0, '<msg2@mail>', 20);
            "#,
        )
        .expect("seed hyphenated test schema");
        conn
    }

    #[test]
    fn mailbox_like_characters_are_literal_and_participant_is_to_or_cc() {
        let mut conn = make_test_db();
        conn.execute_batch(
            "UPDATE mailboxes SET url='imap://a/SentX20Items1';
            UPDATE recipients SET type=2;",
        )
        .expect("set up");
        for filters in [
            SearchFilters {
                mailbox: Some("Sent%20Items"),
                ..Default::default()
            },
            SearchFilters {
                mailbox: Some("Items_"),
                ..Default::default()
            },
            SearchFilters {
                participant: Some("bob@example.com"),
                ..Default::default()
            },
        ] {
            let filters = SearchFilters {
                limit: 5,
                ..filters
            };
            let (rows, total) =
                search_page_by_criterion(&mut conn, None, &filters, true).expect("query");
            assert_eq!(total, Some(0));
            assert!(rows.is_empty());
        }
    }

    #[test]
    fn account_scope_treats_wildcards_and_case_literally() {
        let conn = make_test_db();
        conn.execute(
            "UPDATE mailboxes SET url = 'imap://a_b%/INBOX' WHERE ROWID = 1",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO mailboxes VALUES (2, 'imap://axbX/INBOX')", [])
            .unwrap();
        conn.execute("UPDATE messages SET mailbox = 2 WHERE ROWID = 2", [])
            .unwrap();
        let allowed = vec!["imap://a_b%".to_string()];
        let filters = SearchFilters {
            allowed_accounts: Some(&allowed),
            limit: 20,
            ..Default::default()
        };
        let rows = search_messages_by_criterion(&conn, None, &filters).unwrap();
        assert_eq!(
            rows.iter().map(|row| row.rowid).collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(
            count_messages_by_criterion(&conn, None, &filters).unwrap(),
            1
        );
        let exact = SearchFilters {
            account: Some("imap://a_b%"),
            allowed_accounts: None,
            ..filters
        };
        assert_eq!(count_messages_by_criterion(&conn, None, &exact).unwrap(), 1);
        let different_case = SearchFilters {
            account: Some("IMAP://a_b%"),
            ..exact
        };
        assert_eq!(
            count_messages_by_criterion(&conn, None, &different_case).unwrap(),
            0
        );
    }

    #[test]
    fn search_by_subject_returns_matching_messages() {
        let conn = make_test_db();
        let results = search_messages(
            &conn,
            Some("Q3"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            20,
            0,
        )
        .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].subject, Some("Q3 Review".to_string()));
    }

    #[test]
    fn search_by_literal_subject_ands_with_account_and_mailbox() {
        // Two accounts hold the same literal subject, so only the other
        // Filters can separate them.
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(
            r#"
            CREATE TABLE subjects (ROWID INTEGER PRIMARY KEY, subject TEXT);
            CREATE TABLE addresses (ROWID INTEGER PRIMARY KEY, address TEXT);
            CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
            CREATE TABLE messages (
                ROWID INTEGER PRIMARY KEY,
                subject INTEGER REFERENCES subjects,
                sender INTEGER REFERENCES addresses,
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

            INSERT INTO subjects VALUES (1, 'Q3 Review'), (2, 'Q3 Review');
            INSERT INTO mailboxes VALUES
                (1, 'imap://account-a/INBOX'),
                (2, 'ews://account-b/Inbox');
            INSERT INTO message_global_data VALUES (10, 111, '<a@mail>'), (20, 222, '<b@mail>');
            INSERT INTO messages VALUES (1, 1, NULL, 1, 0, 0, '<a@mail>', 10);
            INSERT INTO messages VALUES (2, 2, NULL, 2, 0, 0, '<b@mail>', 20);
            "#,
        )
        .expect("seed two accounts");

        let subject = SubjectCriterion::Literal("Q3 Review".to_string());

        fn filters<'a>(account: Option<&'a str>, mailbox: Option<&'a str>) -> SearchFilters<'a> {
            SearchFilters {
                account,
                mailbox,
                limit: 20,
                ..SearchFilters::default()
            }
        }

        let ids = |rows: &[MessageRow]| {
            let mut ids = rows.iter().map(|row| row.rowid).collect::<Vec<_>>();
            ids.sort_unstable();
            ids
        };

        // The literal subject on its own matches both accounts.
        let all =
            search_messages_by_criterion(&conn, Some(&subject), &filters(None, None)).unwrap();
        assert_eq!(ids(&all), vec![1, 2]);

        // The account Filter narrows the literal match to one account.
        let in_a = search_messages_by_criterion(
            &conn,
            Some(&subject),
            &filters(Some("imap://account-a"), None),
        )
        .unwrap();
        assert_eq!(
            ids(&in_a),
            vec![1],
            "the account Filter must AND with the literal subject"
        );

        let in_b = search_messages_by_criterion(
            &conn,
            Some(&subject),
            &filters(Some("ews://account-b"), None),
        )
        .unwrap();
        assert_eq!(ids(&in_b), vec![2]);

        // No row satisfies an account and a mailbox Filter from different
        // accounts, so the literal subject cannot widen the result.
        let contradictory = search_messages_by_criterion(
            &conn,
            Some(&subject),
            &filters(Some("imap://account-a"), Some("ews")),
        )
        .unwrap();
        assert!(
            contradictory.is_empty(),
            "account and mailbox Filters must both hold: {contradictory:?}"
        );
    }

    #[test]
    fn search_by_subject_with_multiple_tokens_uses_and_logic() {
        let conn = make_test_db();

        let results = search_messages(
            &conn,
            Some("Q3 Review"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            20,
            0,
        )
        .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].subject, Some("Q3 Review".to_string()));

        let results = search_messages(
            &conn,
            Some("Q3 Budget"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            20,
            0,
        )
        .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].subject, Some("Budget Planning".to_string()));
    }

    #[test]
    fn search_by_sender_returns_matching_messages() {
        let conn = make_test_db();
        let results = search_messages(
            &conn,
            None,
            None,
            None,
            Some("alice@example.com"),
            None,
            None,
            None,
            None,
            20,
            0,
        )
        .unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn search_by_sender_uses_messages_sender_when_sender_addresses_is_empty() {
        let conn = make_direct_sender_test_db();
        let results = search_messages(
            &conn,
            None,
            None,
            None,
            Some("direct@example.com"),
            None,
            None,
            None,
            None,
            20,
            0,
        )
        .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].sender.as_deref(), Some("direct@example.com"));
    }

    #[test]
    fn search_with_no_filters_returns_all_messages() {
        let conn = make_test_db();
        let results =
            search_messages(&conn, None, None, None, None, None, None, None, None, 20, 0).unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn search_by_participant_returns_matching_messages() {
        let conn = make_test_db();
        let results = search_messages(
            &conn,
            None,
            None,
            None,
            None,
            Some("bob@example.com"),
            None,
            None,
            None,
            20,
            0,
        )
        .unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn search_by_account_returns_matching_messages() {
        let conn = make_test_db();
        let results = search_messages(
            &conn,
            None,
            None,
            None,
            None,
            None,
            Some("imap://alice@mail.example.com"),
            None,
            None,
            20,
            0,
        )
        .unwrap();
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn search_by_allowlist_returns_only_allowed_accounts() {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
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
            CREATE TABLE message_global_data (ROWID INTEGER PRIMARY KEY, message_id INTEGER, message_id_header TEXT);

            INSERT INTO subjects VALUES (1, 'Allowed'), (2, 'Blocked');
            INSERT INTO mailboxes VALUES (1, 'ews://allowed/Inbox'), (2, 'imap://blocked/INBOX');
            INSERT INTO messages VALUES (1, 1, NULL, 1, 0, 0, 'm1', NULL);
            INSERT INTO messages VALUES (2, 2, NULL, 2, 0, 0, 'm2', NULL);
            "#,
        )
        .expect("seed sqlite");

        let results = search_messages(
            &conn,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(&["ews://allowed".to_string()]),
            None,
            20,
            0,
        )
        .unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].rowid, 1);
    }

    #[test]
    fn get_message_by_id_returns_message() {
        let conn = make_test_db();
        let result = get_message_by_id(&conn, 1).unwrap();
        assert!(result.is_some());
        let msg = result.unwrap();
        assert_eq!(msg.subject, Some("Q3 Review".to_string()));
    }

    #[test]
    fn get_message_by_id_uses_messages_sender_when_sender_addresses_is_empty() {
        let conn = make_direct_sender_test_db();
        let message = get_message_by_id(&conn, 1)
            .unwrap()
            .expect("message should exist");

        assert_eq!(message.sender.as_deref(), Some("direct@example.com"));
    }

    #[test]
    fn get_message_by_id_not_found_returns_none() {
        let conn = make_test_db();
        let result = get_message_by_id(&conn, 999).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn get_recipients_returns_to_recipients() {
        let conn = make_test_db();
        let recipients = get_recipients(&conn, 1).unwrap();
        assert_eq!(recipients.len(), 1);
        assert_eq!(recipients[0], ("bob@example.com".to_string(), 1));
    }

    #[test]
    fn list_mailboxes_returns_all_mailboxes() {
        let conn = make_test_db();
        let mailboxes = list_mailboxes(&conn).unwrap();
        assert_eq!(mailboxes.len(), 1);
        assert!(mailboxes[0].1.contains("INBOX"));
    }

    #[test]
    fn list_accounts_groups_mailboxes_by_url_prefix() {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(
            r#"
            CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
            CREATE TABLE messages (ROWID INTEGER PRIMARY KEY, mailbox INTEGER, date_sent INTEGER, date_received INTEGER, message_id TEXT, subject INTEGER, sender INTEGER, global_message_id INTEGER);
            CREATE TABLE message_global_data (ROWID INTEGER PRIMARY KEY, message_id INTEGER, message_id_header TEXT);

            INSERT INTO mailboxes VALUES (1, 'ews://account-b/Inbox');
            INSERT INTO mailboxes VALUES (2, 'ews://account-b/Sent Items');
            INSERT INTO mailboxes VALUES (3, 'imap://account-a/INBOX');

            INSERT INTO messages VALUES (1, 1, 0, 0, 'm1', NULL, NULL, NULL);
            INSERT INTO messages VALUES (2, 2, 0, 0, 'm2', NULL, NULL, NULL);
            INSERT INTO messages VALUES (3, 3, 0, 0, 'm3', NULL, NULL, NULL);
            "#,
        )
        .expect("seed sqlite");

        let accounts = list_accounts(&conn).unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].account_id, "ews://account-b");
        assert_eq!(accounts[0].mailbox_count, 2);
        assert_eq!(accounts[0].message_count, 2);
        assert_eq!(accounts[1].account_id, "imap://account-a");
    }

    #[test]
    fn count_messages_in_mailbox_returns_correct_count() {
        let conn = make_test_db();
        let count = count_messages_in_mailbox(&conn, 1).unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn detect_epoch_offset_for_coredata_seed() {
        let conn = make_test_db();
        assert_eq!(
            detect_epoch_offset_seconds(&conn).unwrap(),
            COREDATA_EPOCH_OFFSET
        );
    }

    #[test]
    fn address_exists_returns_expected_value() {
        let conn = make_test_db();
        assert!(address_exists(&conn, "alice@example.com").unwrap());
        assert!(!address_exists(&conn, "nobody@example.com").unwrap());
    }

    #[test]
    fn search_messages_handles_integer_message_id_column() {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(
            r#"
            CREATE TABLE subjects (ROWID INTEGER PRIMARY KEY, subject TEXT);
            CREATE TABLE addresses (ROWID INTEGER PRIMARY KEY, address TEXT);
            CREATE TABLE sender_addresses (ROWID INTEGER PRIMARY KEY, address INTEGER REFERENCES addresses);
            CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
            CREATE TABLE messages (
                ROWID INTEGER PRIMARY KEY,
                subject INTEGER REFERENCES subjects,
                sender INTEGER REFERENCES sender_addresses,
                mailbox INTEGER REFERENCES mailboxes,
                date_sent INTEGER,
                date_received INTEGER,
                message_id INTEGER,
                global_message_id INTEGER
            );
            CREATE TABLE message_global_data (ROWID INTEGER PRIMARY KEY, message_id INTEGER, message_id_header TEXT);

            INSERT INTO subjects VALUES (1, 'Today');
            INSERT INTO addresses VALUES (1, 'sender@example.com');
            INSERT INTO sender_addresses VALUES (1, 1);
            INSERT INTO mailboxes VALUES (1, 'ews://account/Inbox');
            INSERT INTO message_global_data VALUES (1, 123456, '<int-msg@example.com>');
            INSERT INTO messages VALUES (1, 1, 1, 1, 0, 0, 123456, 1);
            "#,
        )
        .expect("seed sqlite");

        let results = search_messages(
            &conn,
            Some("Today"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            20,
            0,
        )
        .expect("search should succeed");

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].message_id.as_deref(), Some("123456"));
    }

    #[test]
    fn get_recipients_empty() {
        let conn = rusqlite::Connection::open_in_memory().expect("in-memory sqlite");
        conn.execute_batch(
            r#"
            CREATE TABLE recipients (message INTEGER, address INTEGER, type INTEGER);
            CREATE TABLE addresses (ROWID INTEGER PRIMARY KEY, address TEXT);
            "#,
        )
        .expect("create tables");

        let recipients = get_recipients(&conn, 1).expect("query should succeed");
        assert!(recipients.is_empty());
    }

    #[test]
    fn search_messages_with_mailbox_filter() {
        let conn = make_test_db();
        let results = search_messages(
            &conn,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("INBOX"),
            20,
            0,
        )
        .expect("search should succeed");

        assert!(!results.is_empty());
    }

    #[test]
    fn search_messages_with_offset() {
        let conn = make_test_db();
        let results = search_messages(
            &conn,
            Some("Test"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            20,
            10,
        )
        .expect("search should succeed");

        let _ = results.len();
    }

    #[test]
    fn search_empty_query_falls_back_to_exact_like() {
        let conn = make_hyphenated_test_db();
        let results = search_messages(
            &conn,
            Some("Status"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            20,
            0,
        )
        .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].subject,
            Some("ABC Project || Status Report".to_string())
        );
    }

    #[test]
    fn search_tokenize_splits_on_non_alphanumeric() {
        let tokens = tokenize("ABC-ZZ || Report");
        assert!(tokens.len() >= 2, "Expected >= 2 tokens, got {:?}", tokens);
        assert!(tokens.iter().any(|token| token.contains("ABC")));
        assert!(tokens.iter().any(|token| token.contains("Report")));
    }

    #[test]
    fn search_by_hyphenated_token_finds_match() {
        let conn = make_hyphenated_test_db();
        let results = search_messages(
            &conn,
            Some("ABC-ZZ"),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            20,
            0,
        )
        .unwrap();
        assert_eq!(results.len(), 2);
        let subjects: Vec<_> = results
            .iter()
            .filter_map(|row| row.subject.as_deref())
            .collect();
        assert!(subjects.iter().any(|subject| subject.contains("ABC")));
    }

    /// Seed a standalone SQLite file with message rows for count/page tests.
    ///
    /// Each tuple is `(rowid, subject, mailbox_rowid, message_id_header)`. The
    /// schema carries the joins the search query expects.
    fn seed_counted_db(path: &std::path::Path, rows: &[(i64, &str, i64, &str)]) {
        let conn = Connection::open(path).expect("open counted db");
        conn.execute_batch(
            r#"
            CREATE TABLE subjects (ROWID INTEGER PRIMARY KEY, subject TEXT);
            CREATE TABLE addresses (ROWID INTEGER PRIMARY KEY, address TEXT);
            CREATE TABLE mailboxes (ROWID INTEGER PRIMARY KEY, url TEXT);
            CREATE TABLE messages (
                ROWID INTEGER PRIMARY KEY,
                subject INTEGER,
                sender INTEGER,
                mailbox INTEGER,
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
            INSERT INTO mailboxes VALUES
                (1, 'imap://account-a/INBOX'),
                (2, 'ews://account-b/Inbox');
            "#,
        )
        .expect("counted schema");

        for (rowid, subject, mailbox, header) in rows {
            conn.execute(
                "INSERT INTO subjects (ROWID, subject) VALUES (?1, ?2)",
                params![rowid, subject],
            )
            .expect("subject");
            conn.execute(
                "INSERT INTO message_global_data (ROWID, message_id, message_id_header) VALUES (?1, ?1, ?2)",
                params![rowid, header],
            )
            .expect("global data");
            conn.execute(
                "INSERT INTO messages (ROWID, subject, sender, mailbox, date_sent, date_received, message_id, global_message_id) \
                 VALUES (?1, ?1, NULL, ?2, 0, 0, ?3, ?1)",
                params![rowid, mailbox, header],
            )
            .expect("message");
        }
    }

    #[test]
    fn count_messages_by_criterion_counts_the_corpus_across_page_bounds() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("count.db");
        seed_counted_db(
            &path,
            &[
                // Two allowed rows share one RFC Message-ID: the count must
                // still report index rows, not distinct headers.
                (1, "Count Marker", 1, "<same@mail>"),
                (2, "Count Marker", 1, "<same@mail>"),
                (3, "Count Marker", 1, "<three@mail>"),
                // One matching row sits outside the permitted account.
                (4, "Count Marker", 2, "<four@mail>"),
            ],
        );

        let conn = Connection::open(&path).expect("open db");
        let subject = SubjectCriterion::Literal("Count Marker".to_string());
        let first_page = SearchFilters {
            limit: 2,
            offset: 0,
            ..Default::default()
        };

        assert_eq!(
            count_messages_by_criterion(&conn, Some(&subject), &first_page).unwrap(),
            4,
            "the count covers the whole Corpus, not the Page"
        );
        assert_eq!(
            search_messages_by_criterion(&conn, Some(&subject), &first_page)
                .unwrap()
                .len(),
            2
        );

        let later_page = SearchFilters {
            limit: 2,
            offset: 3,
            ..Default::default()
        };
        assert_eq!(
            search_messages_by_criterion(&conn, Some(&subject), &later_page)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            count_messages_by_criterion(&conn, Some(&subject), &later_page).unwrap(),
            4,
            "an offset does not change the Corpus size"
        );

        let allowed = vec!["imap://account-a".to_string()];
        let scoped = SearchFilters {
            limit: 2,
            offset: 0,
            allowed_accounts: Some(&allowed),
            ..Default::default()
        };
        assert_eq!(
            count_messages_by_criterion(&conn, Some(&subject), &scoped).unwrap(),
            3,
            "the count applies the same account Scope as the Page"
        );
    }

    #[test]
    fn search_page_by_criterion_reports_an_exact_count() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("page.db");
        seed_counted_db(
            &path,
            &[
                (1, "Count Marker", 1, "<a@mail>"),
                (2, "Count Marker", 1, "<b@mail>"),
                (3, "Count Marker", 1, "<c@mail>"),
            ],
        );

        let mut conn = Connection::open(&path).expect("open db");
        let subject = SubjectCriterion::Literal("Count Marker".to_string());
        let filters = SearchFilters {
            limit: 2,
            offset: 0,
            ..Default::default()
        };

        let (rows, total) =
            search_page_by_criterion(&mut conn, Some(&subject), &filters, true).unwrap();
        assert_eq!(rows.len(), 2, "the Page honours its own limit");
        assert_eq!(total, Some(3), "the count ignores the Page bounds");

        let (rows, total) =
            search_page_by_criterion(&mut conn, Some(&subject), &filters, false).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(total, None, "an ordinary Page skips the count");
    }

    #[test]
    fn count_and_page_share_one_read_snapshot_under_a_writer() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("snapshot.db");
        seed_counted_db(
            &path,
            &[
                (1, "Snapshot Marker", 1, "<a@mail>"),
                (2, "Snapshot Marker", 1, "<b@mail>"),
                (3, "Snapshot Marker", 1, "<c@mail>"),
            ],
        );

        let setup = Connection::open(&path).expect("open setup");
        setup
            .pragma_update(None, "journal_mode", "WAL")
            .expect("enable WAL");
        drop(setup);

        let mut reader = Connection::open(&path).expect("open reader");
        let writer = Connection::open(&path).expect("open writer");
        let subject = SubjectCriterion::Literal("Snapshot Marker".to_string());
        let filters = SearchFilters {
            limit: 10,
            offset: 0,
            ..Default::default()
        };

        COUNT_CHECKPOINT.set(Some(Box::new(move || {
        // A writer commits a fourth row after the reader's first statement.
        writer
        .execute_batch(
            r#"
                INSERT INTO subjects (ROWID, subject) VALUES (4, 'Snapshot Marker');
                INSERT INTO message_global_data (ROWID, message_id, message_id_header)
                    VALUES (4, 4, '<d@mail>');
                INSERT INTO messages (ROWID, subject, sender, mailbox, date_sent, date_received, message_id, global_message_id)
                    VALUES (4, 4, NULL, 1, 0, 0, '<d@mail>', 4);
                "#,
        )
        .expect("writer commit");

        })));
        let (rows, before) =
            search_page_by_criterion(&mut reader, Some(&subject), &filters, true).unwrap();

        assert_eq!(before, Some(3));
        assert_eq!(
            rows.len(),
            3,
            "the Page must describe the same snapshot as the count"
        );

        let (next_page, after) =
            search_page_by_criterion(&mut reader, Some(&subject), &filters, true).unwrap();
        assert_eq!(after, Some(4), "the next call observes the committed row");
        assert_eq!(next_page.len(), 4);
        assert_eq!(next_page[0].rowid, 4);
    }

    #[test]
    fn count_eligibility_matches_the_page_for_date_sender_and_participant() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("filters.db");
        seed_counted_db(
            &path,
            &[
                (1, "Filter Marker", 1, "<one@mail>"),
                (2, "Filter Marker", 1, "<two@mail>"),
                (3, "Filter Marker", 1, "<three@mail>"),
            ],
        );

        let conn = Connection::open(&path).expect("open db");
        conn.execute_batch(
            r#"
            CREATE TABLE recipients (message INTEGER, address INTEGER, type INTEGER);
            INSERT INTO addresses (ROWID, address) VALUES
                (1, 'alice@example.com'), (2, 'bob@example.com');
            INSERT INTO recipients VALUES (1, 1, 1);
            UPDATE messages SET sender = 1, date_received = 100 WHERE ROWID = 1;
            UPDATE messages SET sender = 2, date_received = 200 WHERE ROWID = 2;
            UPDATE messages SET sender = 3, date_received = 300 WHERE ROWID = 3;
            "#,
        )
        .expect("seed filter columns");

        let subject = SubjectCriterion::Literal("Filter Marker".to_string());
        let assert_matching_eligibility = |filters: &SearchFilters<'_>, expected: usize| {
            let rows =
                search_messages_by_criterion(&conn, Some(&subject), filters).expect("page query");
            let total =
                count_messages_by_criterion(&conn, Some(&subject), filters).expect("count query");
            assert_eq!(rows.len(), expected);
            assert_eq!(
                total, expected as u64,
                "the count must apply the same predicate as the Page"
            );
        };

        assert_matching_eligibility(
            &SearchFilters {
                sender: Some("alice@example.com"),
                limit: 10,
                ..Default::default()
            },
            1,
        );
        assert_matching_eligibility(
            &SearchFilters {
                participant: Some("alice@example.com"),
                limit: 10,
                ..Default::default()
            },
            1,
        );
        assert_matching_eligibility(
            &SearchFilters {
                date_from: Some(200 + COREDATA_EPOCH_OFFSET),
                limit: 10,
                ..Default::default()
            },
            2,
        );
        assert_matching_eligibility(
            &SearchFilters {
                date_to: Some(100 + COREDATA_EPOCH_OFFSET),
                limit: 10,
                ..Default::default()
            },
            1,
        );
    }

    #[test]
    fn tokenize_filters_short_tokens() {
        let tokens = tokenize("FW: RE test");
        assert!(!tokens.contains(&"FW".to_string()));
        assert!(!tokens.contains(&"RE".to_string()));
        assert!(tokens.contains(&"test".to_string()));
    }
}
