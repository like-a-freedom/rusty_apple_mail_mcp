use std::path::{Path, PathBuf};

pub fn envelope_db_path(mail_directory: &Path, mail_version: &str) -> PathBuf {
    mail_directory
        .join(mail_version)
        .join("MailData")
        .join("Envelope Index")
}

pub fn default_mail_directory() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("~"))
        .join("Library/Mail")
}

pub fn normalize_mail_directory(path: PathBuf) -> PathBuf {
    if let Ok(relative) = path.strip_prefix("~")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(relative);
    }
    path
}

pub fn expand_mail_directory(raw: &str) -> PathBuf {
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("~"));
    }

    if let Some(stripped) = raw.strip_prefix("~/")
        && let Some(home_dir) = dirs::home_dir()
    {
        return home_dir.join(stripped);
    }

    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{LazyLock, Mutex};

    static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    #[test]
    fn expand_mail_directory_expands_tilde_prefix() {
        let _guard = ENV_LOCK.lock().expect("env lock");
        let expected = dirs::home_dir().expect("home dir").join("Library/Mail");

        assert_eq!(expand_mail_directory("~/Library/Mail"), expected);
    }
    #[cfg(unix)]
    #[test]
    fn native_paths_survive_normalization() {
        use std::os::unix::ffi::OsStrExt;
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(b"/mail/\xff"));
        assert_eq!(normalize_mail_directory(path.clone()), path);
    }
}
