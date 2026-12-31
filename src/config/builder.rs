use std::collections::HashMap;
use std::path::PathBuf;

use crate::error::MailMcpError;

use super::MailConfig;
use super::accounts::load_account_metadata_for_selectors;
use super::parser::{MailConfigOverrides, parse_account_selectors};
use super::paths::{default_mail_directory, normalize_mail_directory};
use super::yaml_config::YamlConfig;

fn env_text(key: &str) -> Result<Option<String>, MailMcpError> {
    std::env::var_os(key)
        .map(|value| {
            value
                .into_string()
                .map_err(|_| MailMcpError::Config(format!("{key} must be valid UTF-8")))
        })
        .transpose()
}

fn account_selectors(
    explicit: Option<Vec<String>>,
    from_yaml: Option<String>,
) -> Result<Vec<String>, MailMcpError> {
    match explicit {
        Some(accounts) if accounts.is_empty() => Err(MailMcpError::Config(
            "Explicit account scope must not be empty".into(),
        )),
        Some(accounts) => Ok(accounts),
        None => {
            let from_env = env_text("APPLE_MAIL_ACCOUNT")?;
            let raw = from_env.as_deref().or(from_yaml.as_deref());
            parse_account_selectors(raw)
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
enum AccountLookup {
    #[default]
    Disabled,
    ScopeOnly,
    Discovery,
}

/// Builder for MailConfig with automatic env var and default resolution.
#[derive(Debug, Default)]
pub struct MailConfigBuilder {
    mail_directory: Option<PathBuf>,
    mail_version: Option<String>,
    allowed_accounts: Option<Vec<String>>,
    lookup: AccountLookup,
}

impl MailConfigBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mail_directory(mut self, path: PathBuf) -> Self {
        self.mail_directory = Some(path);
        self
    }

    pub fn mail_version(mut self, version: String) -> Self {
        self.mail_version = Some(version);
        self
    }

    pub fn allowed_accounts(mut self, accounts: Vec<String>) -> Self {
        self.allowed_accounts = Some(accounts);
        self
    }

    pub fn load_account_metadata(mut self) -> Self {
        self.lookup = AccountLookup::Discovery;
        self
    }

    pub fn build(self) -> Result<MailConfig, MailMcpError> {
        let yaml = YamlConfig::try_load()?.unwrap_or_default();

        let mail_directory = match self.mail_directory {
            Some(path) => path,
            None => match std::env::var_os("APPLE_MAIL_DIR") {
                Some(dir) => PathBuf::from(dir),
                None => match yaml.apple_mail_dir {
                    Some(dir) => super::yaml_config::expand_tilde(&dir),
                    None => default_mail_directory(),
                },
            },
        };
        let mail_directory = normalize_mail_directory(mail_directory);

        let mail_version = match self.mail_version {
            Some(v) => v,
            None => env_text("APPLE_MAIL_VERSION")?
                .or(yaml.apple_mail_version)
                .unwrap_or_else(|| "V10".to_string()),
        };

        let account_selectors = account_selectors(self.allowed_accounts, yaml.apple_mail_account)?;
        let log_level = std::env::var("APPLE_MAIL_LOG_LEVEL")
            .ok()
            .or(yaml.log_level);

        let account_metadata =
            if !account_selectors.is_empty() && self.lookup != AccountLookup::Disabled {
                load_account_metadata_for_selectors(&account_selectors)?
            } else {
                HashMap::new()
            };

        let allowed_account_ids = if account_selectors.is_empty() {
            None
        } else {
            Some(crate::accounts::resolve_account_selectors(
                &account_selectors,
                &account_metadata,
            )?)
        };

        let config = MailConfig::new(
            mail_directory,
            mail_version,
            allowed_account_ids,
            account_metadata,
            log_level,
        )?;
        if self.lookup == AccountLookup::Discovery {
            Ok(config.with_account_details())
        } else {
            Ok(config)
        }
    }

    /// Build from CLI overrides.
    pub fn from_overrides(overrides: MailConfigOverrides) -> Result<MailConfig, MailMcpError> {
        let mut builder = MailConfigBuilder::new();
        if let Some(dir) = overrides.mail_directory {
            builder = builder.mail_directory(dir);
        }
        if let Some(ver) = overrides.mail_version {
            builder = builder.mail_version(ver);
        }
        if let Some(accounts) = overrides.account {
            let selectors = parse_account_selectors(Some(&accounts))?;
            builder = builder.allowed_accounts(selectors);
        }
        builder.lookup = AccountLookup::ScopeOnly;
        builder.build()
    }
}
