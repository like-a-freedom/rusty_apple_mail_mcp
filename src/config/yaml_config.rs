use std::path::PathBuf;

const CONFIG_FILENAME: &str = "config.yaml";

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct YamlConfig {
    pub apple_mail_dir: Option<String>,
    pub apple_mail_version: Option<String>,
    #[serde(default, deserialize_with = "explicit_scope")]
    pub apple_mail_account: Option<String>,
    pub log_level: Option<String>,
}

// An absent key opts out of scoping. An explicitly empty allowlist is a configuration error.
fn explicit_scope<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    use serde::Deserialize;
    Option::<String>::deserialize(input)?
        .filter(|s| s.split(',').any(|part| !part.trim().is_empty()))
        .map(Some)
        .ok_or_else(|| serde::de::Error::custom("empty account scope"))
}

impl YamlConfig {
    /// Best-effort configuration for callers of the legacy optional API.
    pub fn load() -> Option<Self> {
        Self::try_load().ok().flatten()
    }

    // Only absence allows fallback. An unreadable or malformed allowlist must
    // never turn a restricted launch into an unrestricted one.
    pub(super) fn try_load() -> Result<Option<Self>, crate::error::MailMcpError> {
        for path in [Self::config_path(), Self::config_path_home()]
            .into_iter()
            .flatten()
        {
            if let Some(config) = Self::read(&path)? {
                return Ok(Some(config));
            }
        }
        Ok(None)
    }

    fn read(path: &std::path::Path) -> Result<Option<Self>, crate::error::MailMcpError> {
        use crate::error::MailMcpError;
        let yaml = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => {
                return Ok(None);
            }
            Err(error) => {
                return Err(MailMcpError::Config(format!(
                    "Cannot read {} ({error})",
                    path.display()
                )));
            }
        };
        serde_saphyr::from_str(&yaml).map(Some).map_err(|_| MailMcpError::Config(format!(
            "Invalid configuration in {}. Check YAML syntax and supported keys in config.example.yaml.", path.display()
        )))
    }

    fn config_path() -> Option<PathBuf> {
        let exe_dir = std::env::current_exe().ok()?;
        let dir = exe_dir.parent()?;
        Some(dir.join(CONFIG_FILENAME))
    }

    fn config_path_home() -> Option<PathBuf> {
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
        Some(
            PathBuf::from(home)
                .join(".config")
                .join("rusty_apple_mail_mcp")
                .join(CONFIG_FILENAME),
        )
    }
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(stripped) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(stripped);
    }
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn yaml_preserves_unicode_nulls_aliases_and_comments() {
        let config: super::YamlConfig = serde_saphyr::from_str(
            "apple_mail_dir: &path '/Почта/Inbox' # local path\napple_mail_account: *path\nlog_level: null\n"
        ).expect("YAML compatibility");
        assert_eq!(config.apple_mail_dir.as_deref(), Some("/Почта/Inbox"));
        assert_eq!(config.apple_mail_account, config.apple_mail_dir);
        assert!(config.log_level.is_none());
    }

    use super::*;
    use tempfile::TempDir;

    #[test]
    fn yaml_config_default_is_all_none() {
        let config = YamlConfig::default();
        assert!(config.apple_mail_dir.is_none());
        assert!(config.apple_mail_version.is_none());
        assert!(config.apple_mail_account.is_none());
        assert!(config.log_level.is_none());
    }

    #[test]
    fn yaml_config_loads_from_valid_yaml() {
        let yaml = r#"
apple_mail_dir: "/custom/mail"
apple_mail_version: "V9"
apple_mail_account: "Work Email"
log_level: "debug"
"#;
        let config: YamlConfig = serde_saphyr::from_str(yaml).expect("valid yaml");
        assert_eq!(config.apple_mail_dir.as_deref(), Some("/custom/mail"));
        assert_eq!(config.apple_mail_version.as_deref(), Some("V9"));
        assert_eq!(config.apple_mail_account.as_deref(), Some("Work Email"));
        assert_eq!(config.log_level.as_deref(), Some("debug"));
    }

    #[test]
    fn yaml_config_loads_partial_yaml() {
        let yaml = r#"
apple_mail_version: "V8"
"#;
        let config: YamlConfig = serde_saphyr::from_str(yaml).expect("partial yaml");
        assert!(config.apple_mail_dir.is_none());
        assert_eq!(config.apple_mail_version.as_deref(), Some("V8"));
        assert!(config.apple_mail_account.is_none());
        assert!(config.log_level.is_none());
    }

    #[test]
    fn yaml_config_loads_empty_yaml() {
        let config: YamlConfig = serde_saphyr::from_str("").expect("empty yaml");
        assert_eq!(config, YamlConfig::default());
    }

    #[test]
    fn expand_tilde_expands_prefix() {
        let home = dirs::home_dir().expect("home dir");
        assert_eq!(expand_tilde("~/Mail"), home.join("Mail"));
    }

    #[test]
    fn expand_tilde_no_prefix() {
        assert_eq!(
            expand_tilde("/absolute/path"),
            PathBuf::from("/absolute/path")
        );
    }

    #[test]
    fn yaml_config_loads_from_file_in_home() {
        let temp_dir = TempDir::new().expect("temp dir");
        let config_dir = temp_dir.path().join(".config").join("rusty_apple_mail_mcp");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::fs::write(
            config_dir.join(CONFIG_FILENAME),
            "apple_mail_version: \"V9\"\n",
        )
        .expect("write config");

        let config = YamlConfig::read(&config_dir.join(CONFIG_FILENAME))
            .unwrap()
            .unwrap();
        assert_eq!(config.apple_mail_version.as_deref(), Some("V9"));
    }
}
