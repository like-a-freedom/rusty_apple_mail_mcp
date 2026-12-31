//! Timestamp epoch detection helpers for Apple Mail `SQLite` data.

use rusqlite::Connection;
use time::OffsetDateTime;

use crate::error::MailMcpError;

/// `CoreData` epoch offset: seconds from 1970-01-01 to 2001-01-01.
pub const COREDATA_EPOCH_OFFSET: i64 = 978_307_200;

/// Detect the timestamp offset used by the Apple Mail database.
///
/// Returns `0` for Unix epoch or [`COREDATA_EPOCH_OFFSET`] for `CoreData` epoch.
///
/// # Errors
///
/// Returns [`MailMcpError::Sqlite`] if the query fails.
pub fn detect_epoch_offset_seconds(conn: &Connection) -> Result<i64, MailMcpError> {
    Ok(latest_timestamp(conn)?.map_or(0, infer_epoch_offset_from_sample))
}

fn latest_timestamp(conn: &Connection) -> Result<Option<i64>, MailMcpError> {
    // Keep MAX(date_received) eligible for an index lookup. Sent dates only
    // contribute for messages with no received date, as in COALESCE.
    let (received, sent): (Option<i64>, Option<i64>) = conn.query_row(
        "SELECT MAX(date_received),
                (SELECT MAX(date_sent) FROM messages WHERE date_received IS NULL)
         FROM messages",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(received.max(sent))
}

/// An old Unix date can also represent a recent CoreData date. Keep the
/// initial estimate for the public getter, and recheck ambiguous snapshots.
#[derive(Debug, Clone, Copy)]
pub(super) struct IndexEpoch(Option<i64>);

impl IndexEpoch {
    pub(super) fn detect(conn: &Connection) -> Result<Self, MailMcpError> {
        Ok(Self(
            latest_timestamp(conn)?.map(infer_epoch_offset_from_sample),
        ))
    }

    pub(super) fn cached(self) -> Option<i64> {
        self.0.filter(|&offset| offset == 0)
    }

    pub(super) fn estimate(self) -> i64 {
        self.0.unwrap_or_default()
    }

    pub(super) fn observe(self, conn: &Connection) -> Result<i64, MailMcpError> {
        match self.cached() {
            Some(offset) => Ok(offset),
            None => detect_epoch_offset_seconds(conn),
        }
    }
}

fn infer_epoch_offset_from_sample(sample: i64) -> i64 {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let unix_year = OffsetDateTime::from_unix_timestamp(sample)
        .ok()
        .map(|dt| dt.year());
    let coredata_year = sample
        .checked_add(COREDATA_EPOCH_OFFSET)
        .and_then(|value| OffsetDateTime::from_unix_timestamp(value).ok())
        .map(|dt| dt.year());

    let unix_plausible = unix_year.is_some_and(|year| (1990..=2100).contains(&year));
    let core_plausible = coredata_year.is_some_and(|year| (1990..=2100).contains(&year));

    match (unix_plausible, core_plausible) {
        (false, true) => COREDATA_EPOCH_OFFSET,
        (true, false) => 0,
        _ => {
            let unix_distance = sample.abs_diff(now);
            let core_distance = i128::from(sample)
                .saturating_add(i128::from(COREDATA_EPOCH_OFFSET))
                .abs_diff(i128::from(now));
            if core_distance < u128::from(unix_distance) {
                COREDATA_EPOCH_OFFSET
            } else {
                0
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_sample_uses_sent_time_only_when_received_time_is_missing() {
        let conn = Connection::open_in_memory().expect("index");
        conn.execute_batch(
            "CREATE TABLE messages(date_received INTEGER, date_sent INTEGER);
             CREATE INDEX by_date ON messages(date_received);
             INSERT INTO messages VALUES(NULL, NULL);",
        )
        .expect("schema");
        assert_eq!(latest_timestamp(&conn).expect("undated"), None);
        conn.execute("INSERT INTO messages VALUES(748051200,1726358400)", [])
            .expect("received");
        assert_eq!(
            latest_timestamp(&conn).expect("received date"),
            Some(748_051_200)
        );
        conn.execute("INSERT INTO messages VALUES(NULL,1609459200)", [])
            .expect("sent only");
        assert_eq!(
            latest_timestamp(&conn).expect("fallback date"),
            Some(1_609_459_200)
        );
    }
}
