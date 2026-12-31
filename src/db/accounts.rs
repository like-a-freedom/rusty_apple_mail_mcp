//! Account aggregation queries derived from mailbox URLs.

use std::collections::BTreeMap;

use rusqlite::Connection;

use crate::domain::MailboxUrl;
use crate::error::MailMcpError;

/// Aggregated account information derived from mailbox URL prefixes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRow {
    /// Canonical account identifier derived from the mailbox URL scheme and host.
    pub account_id: String,
    /// Transport family such as `ews` or `imap`.
    pub account_type: String,
    /// Number of mailboxes attached to this account.
    pub mailbox_count: i64,
    /// Total number of indexed messages across those mailboxes.
    pub message_count: i64,
}

/// List mailbox-derived accounts aggregated by URL prefix.
///
/// # Errors
///
/// Returns [`MailMcpError::Sqlite`] if the query fails.
pub fn list_accounts(conn: &Connection) -> Result<Vec<AccountRow>, MailMcpError> {
    Ok(account_inventory(conn)?
        .into_values()
        .map(|listing| listing.account)
        .collect())
}

pub(crate) struct AccountListing {
    pub account: AccountRow,
    pub mailboxes: Vec<(String, i64)>,
}

pub(super) fn account_inventory(
    conn: &Connection,
) -> Result<BTreeMap<String, AccountListing>, MailMcpError> {
    // One statement keeps account totals consistent with the returned mailbox
    // details, including empty mailboxes during a concurrent Mail sync.
    let mut statement = conn.prepare(
        "SELECT mb.url, COUNT(m.ROWID)
         FROM mailboxes mb LEFT JOIN messages m ON m.mailbox = mb.ROWID
         GROUP BY mb.ROWID ORDER BY mb.url, mb.ROWID",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut grouped = BTreeMap::new();
    for row in rows {
        let (url, count) = row?;
        let Some(id) = mailbox_account_id(&url) else {
            continue;
        };
        let listing = grouped.entry(id).or_insert_with_key(|id| AccountListing {
            account: AccountRow {
                account_id: id.to_owned(),
                account_type: mailbox_scheme(&url).unwrap_or_default(),
                mailbox_count: 0,
                message_count: 0,
            },
            mailboxes: Vec::new(),
        });
        listing.account.mailbox_count += 1;
        listing.account.message_count += count;
        listing.mailboxes.push((url, count));
    }
    Ok(grouped)
}

/// Derive an account identifier from a mailbox URL, for example `ews://account-id`.
#[must_use]
pub fn mailbox_account_id(mailbox_url: &str) -> Option<String> {
    let (scheme, account_host) = MailboxUrl::parse_account_prefix(mailbox_url)?;
    Some(format!("{scheme}://{account_host}"))
}

fn mailbox_scheme(mailbox_url: &str) -> Option<String> {
    MailboxUrl::parse_account_prefix(mailbox_url).map(|(scheme, _)| scheme.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_account_id_parses_standard_url() {
        assert_eq!(
            mailbox_account_id("ews://work.example.com/INBOX"),
            Some("ews://work.example.com".to_string())
        );
    }

    #[test]
    fn mailbox_account_id_returns_none_without_scheme() {
        assert_eq!(mailbox_account_id("just-a-string"), None);
    }

    #[test]
    fn mailbox_account_id_returns_none_without_slash_after_host() {
        assert_eq!(mailbox_account_id("ews://nopath"), None);
    }

    #[test]
    fn mailbox_account_id_handles_imap_url() {
        assert_eq!(
            mailbox_account_id("imap://personal.example.com/INBOX"),
            Some("imap://personal.example.com".to_string())
        );
    }

    #[test]
    fn mailbox_scheme_returns_scheme_for_valid_url() {
        assert_eq!(mailbox_scheme("ews://work/INBOX"), Some("ews".to_string()));
    }

    #[test]
    fn mailbox_scheme_returns_none_without_scheme() {
        assert_eq!(mailbox_scheme("no-scheme"), None);
    }
}
