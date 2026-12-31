use std::collections::HashMap;

use crate::accounts::{AccountMetadata, default_accounts_db_path, load_account_metadata};
use crate::error::MailMcpError;

/// Load account metadata from the system Accounts database for the given selectors.
pub fn load_account_metadata_for_selectors(
    _account_selectors: &[String],
) -> Result<HashMap<String, AccountMetadata>, MailMcpError> {
    let Some(accts_db) = default_accounts_db_path() else {
        return Ok(HashMap::new());
    };
    if !accts_db.try_exists()? {
        return Ok(HashMap::new());
    }
    load_account_metadata(&accts_db)
}

impl super::MailConfig {
    /// Add optional display names and email addresses without changing startup Scope.
    pub(crate) fn with_account_details(mut self) -> Self {
        if self.allowed_account_ids.is_none() && self.account_metadata.is_empty() {
            match load_account_metadata_for_selectors(&[]) {
                Ok(metadata) => self.account_metadata = metadata,
                Err(_) => {
                    tracing::debug!("Account details unavailable, using canonical account IDs")
                }
            }
        }
        self
    }
}
