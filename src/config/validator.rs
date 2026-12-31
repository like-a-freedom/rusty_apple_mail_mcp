use super::MailConfig;
use crate::error::MailMcpError;

/// Validate mail configuration.
pub fn validate_config(config: &MailConfig) -> Result<(), MailMcpError> {
    if config.mail_version.trim().is_empty() {
        return Err(MailMcpError::Config(
            "APPLE_MAIL_VERSION must not be empty".to_string(),
        ));
    }

    let version = std::path::Path::new(&config.mail_version);
    if version.file_name() != Some(version.as_os_str()) {
        return Err(MailMcpError::Config(
            "APPLE_MAIL_VERSION must be one directory name such as V10.".into(),
        ));
    }
    // The configured Mail directory may be a user-selected alias. Its version
    // and MailData directories must remain inside that directory.
    let version_dir = config.mail_directory.join(version);
    for dir in [&version_dir, &version_dir.join("MailData")] {
        match dir.symlink_metadata() {
            Ok(metadata) if metadata.is_symlink() => {
                return Err(MailMcpError::Config(
                    "Mail version and MailData directories must not be symbolic links.".into(),
                ));
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }
    let db_path = config.envelope_db_path();
    if !db_path.try_exists()? {
        return Err(MailMcpError::DatabaseNotFound { path: db_path });
    }

    Ok(())
}
