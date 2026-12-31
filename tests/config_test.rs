//! Run each configuration scenario with its own HOME and environment.

use std::path::{Path, PathBuf};
use std::process::Command;

use rusty_apple_mail_mcp::config::{MailConfigBuilder, MailConfigOverrides};
use rusty_apple_mail_mcp::error::MailMcpError;

fn isolated(env: &[(&str, &str)], check: impl FnOnce(PathBuf)) {
    const CHILD: &str = "MAIL_CONFIG_TEST_CHILD";
    let thread = std::thread::current();
    let name = thread.name().expect("test name");
    if std::env::var(CHILD).as_deref() == Ok(name) {
        let home = PathBuf::from(std::env::var_os("HOME").expect("isolated HOME"));
        check(home.clone());
        std::fs::write(home.join("passed"), name).expect("record execution");
        return;
    }
    let home = tempfile::tempdir().expect("test home");
    let output = Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", name])
        .env_clear()
        .env("HOME", home.path())
        .env(CHILD, name)
        .envs(env.iter().copied())
        .output()
        .expect("run isolated test");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(home.path().join("passed")).expect("test ran"),
        name
    );
}

fn create_db_for_version(base: &Path, version: &str) {
    let dir = base.join(version).join("MailData");
    std::fs::create_dir_all(&dir).expect("mail data dir");
    std::fs::write(dir.join("Envelope Index"), b"sqlite placeholder").expect("db placeholder");
}

fn yaml(home: &Path, text: &str) {
    let dir = home.join(".config/rusty_apple_mail_mcp");
    std::fs::create_dir_all(&dir).expect("config dir");
    std::fs::write(dir.join("config.yaml"), text).expect("write config");
}

#[test]
fn builder_defaults_when_no_env_or_config() {
    isolated(&[], |home| {
        let dir = home.join("Library/Mail");
        create_db_for_version(&dir, "V10");
        let config = MailConfigBuilder::new().build().expect("defaults");
        assert_eq!(config.mail_directory, dir);
        assert_eq!(config.mail_version, "V10");
        assert!(config.allowed_account_ids().is_none());
        assert!(config.log_level.is_none());
    });
}

const MAIL_ENV: &[(&str, &str)] = &[("APPLE_MAIL_DIR", "~/mail"), ("APPLE_MAIL_VERSION", "V9")];

#[test]
fn from_env_uses_env_vars() {
    isolated(MAIL_ENV, |home| {
        let dir = home.join("mail");
        create_db_for_version(&dir, "V9");
        let config = MailConfigBuilder::new().build().expect("env");
        assert_eq!(config.mail_directory, dir);
        assert_eq!(config.mail_version, "V9");
    });
}

#[test]
fn from_env_loads_without_extra_email_configuration() {
    isolated(&[("APPLE_MAIL_DIR", "~")], |home| {
        create_db_for_version(&home, "V10");
        let config = MailConfigBuilder::new()
            .build()
            .expect("missing Accounts database");
        assert_eq!(config.mail_directory, home);
        assert_eq!(config.mail_version, "V10");
    });
}

#[test]
fn from_overrides_prefers_explicit_values_over_environment() {
    isolated(MAIL_ENV, |home| {
        create_db_for_version(&home, "V10");
        let config = MailConfigBuilder::from_overrides(MailConfigOverrides {
            mail_directory: Some(home.clone()),
            mail_version: Some("V10".into()),
            account: None,
        })
        .expect("overrides");
        assert_eq!(config.mail_directory, home);
        assert_eq!(config.mail_version, "V10");
    });
}

#[test]
fn builder_env_vars_override_defaults() {
    isolated(
        &[
            ("APPLE_MAIL_DIR", "~/mail"),
            ("APPLE_MAIL_VERSION", "V9"),
            ("APPLE_MAIL_LOG_LEVEL", "debug"),
        ],
        |home| {
            let dir = home.join("mail");
            create_db_for_version(&dir, "V9");
            let config = MailConfigBuilder::new().build().expect("env");
            assert_eq!(config.mail_directory, dir);
            assert_eq!(config.mail_version, "V9");
            assert_eq!(config.log_level.as_deref(), Some("debug"));
        },
    );
}

#[test]
fn builder_yaml_config_provides_fallback() {
    isolated(&[], |home| {
        create_db_for_version(&home, "V8");
        yaml(&home, "apple_mail_version: V8\nlog_level: info\n");
        let config = MailConfigBuilder::new()
            .mail_directory(home.clone())
            .build()
            .expect("yaml");
        assert_eq!(config.mail_directory, home);
        assert_eq!(config.mail_version, "V8");
        assert_eq!(config.log_level.as_deref(), Some("info"));
    });
}

#[test]
fn builder_cli_overrides_env_overrides_yaml() {
    isolated(MAIL_ENV, |home| {
        yaml(&home, "apple_mail_dir: ~/wrong\napple_mail_version: V7\n");
        let dir = home.join("mail");
        create_db_for_version(&dir, "V8");
        let config = MailConfigBuilder::from_overrides(MailConfigOverrides {
            mail_directory: None,
            mail_version: Some("V8".into()),
            account: None,
        })
        .expect("overrides");
        assert_eq!(config.mail_directory, dir);
        assert_eq!(config.mail_version, "V8");
    });
}

#[test]
fn builder_missing_database_returns_error() {
    isolated(&[], |home| {
        let result = MailConfigBuilder::new().mail_directory(home).build();
        std::assert_matches!(result, Err(MailMcpError::DatabaseNotFound { .. }));
    });
}

#[test]
fn explicitly_empty_builder_scope_never_opens_all_accounts() {
    isolated(&[], |home| {
        create_db_for_version(&home, "V10");
        let result = MailConfigBuilder::new()
            .mail_directory(home)
            .allowed_accounts(Vec::new())
            .build();
        std::assert_matches!(result, Err(MailMcpError::Config(_)));
    });
}

#[test]
fn builder_log_level_from_yaml() {
    isolated(&[], |home| {
        create_db_for_version(&home, "V10");
        yaml(&home, "log_level: debug\n");
        let config = MailConfigBuilder::new()
            .mail_directory(home)
            .build()
            .expect("yaml");
        assert_eq!(config.log_level.as_deref(), Some("debug"));
    });
}

#[test]
fn builder_env_log_level_overrides_yaml() {
    isolated(&[("APPLE_MAIL_LOG_LEVEL", "trace")], |home| {
        create_db_for_version(&home, "V10");
        yaml(&home, "log_level: debug\n");
        let config = MailConfigBuilder::new()
            .mail_directory(home)
            .build()
            .expect("env");
        assert_eq!(config.log_level.as_deref(), Some("trace"));
    });
}
