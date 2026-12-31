//! Timestamp epoch detection helpers for Apple Mail `SQLite` data.

use std::sync::{Arc, OnceLock};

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
    Ok(observed_offset(conn)?.unwrap_or_default())
}

fn observed_offset(conn: &Connection) -> Result<Option<i64>, MailMcpError> {
    let sample: Option<i64> = conn.query_row(
        "SELECT MAX(COALESCE(date_received, date_sent)) FROM messages",
        [],
        |row| row.get(0),
    )?;
    Ok(sample.map(infer_epoch_offset_from_sample))
}

/// Connections to the same index share the first observed date convention.
/// An empty or undated index cannot establish Unix time.
#[derive(Debug, Clone, Default)]
pub(super) struct IndexEpoch(Arc<OnceLock<i64>>);

impl IndexEpoch {
    pub(super) fn detect(conn: &Connection) -> Result<Self, MailMcpError> {
        let epoch = Self::default();
        epoch.observe(conn)?;
        Ok(epoch)
    }

    pub(super) fn cached(&self) -> Option<i64> {
        self.0.get().copied()
    }

    pub(super) fn observe(&self, conn: &Connection) -> Result<i64, MailMcpError> {
        if let Some(offset) = self.cached() {
            return Ok(offset);
        }
        let Some(offset) = observed_offset(conn)? else {
            return Ok(0);
        };
        Ok(*self.0.get_or_init(|| offset))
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
