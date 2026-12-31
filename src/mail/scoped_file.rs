//! Verify that a selected Mail file still belongs to the same local tree.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::MailMcpError;

/// Pin the identity observed during Mail file selection, including in-place changes.
#[derive(Debug)]
pub(super) struct ScopedFile {
    root: PathBuf,
    pub(super) path: PathBuf,
    metadata: fs::Metadata,
}

impl ScopedFile {
    pub(super) fn new(root: &Path, path: &Path, metadata: fs::Metadata) -> Self {
        Self {
            root: root.to_owned(),
            path: path.to_owned(),
            metadata,
        }
    }

    pub(super) fn len(&self) -> u64 {
        self.metadata.len()
    }

    pub(super) fn verify(&self) -> Result<(), MailMcpError> {
        self.check(&self.path.symlink_metadata()?)
    }

    fn check(&self, current: &fs::Metadata) -> Result<(), MailMcpError> {
        if self.unchanged(current)? && check_local_file_tree(&self.root, &self.path)? {
            return Ok(());
        }
        Err(MailMcpError::Validation(
            "Mail file changed while reading. Restart at offset 0.".into(),
        ))
    }

    pub(super) fn open(&self) -> Result<fs::File, MailMcpError> {
        self.verify()?;
        let file = fs::File::open(&self.path)?;
        self.check(&file.metadata()?)?;
        Ok(file)
    }

    fn unchanged(&self, current: &fs::Metadata) -> std::io::Result<bool> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // A same-size rewrite can restore mtime, but also advances inode change time.
            if current.dev() != self.metadata.dev()
                || current.ino() != self.metadata.ino()
                || current.ctime() != self.metadata.ctime()
                || current.ctime_nsec() != self.metadata.ctime_nsec()
            {
                return Ok(false);
            }
        }
        Ok(current.is_file()
            && current.len() == self.metadata.len()
            && current.modified()? == self.metadata.modified()?)
    }
}

/// Distinguish rejected paths from incomplete metadata checks during enumeration.
pub(super) fn check_local_file_tree(root: &Path, path: &Path) -> std::io::Result<bool> {
    let Ok(relative) = path.strip_prefix(root) else {
        return Ok(false);
    };
    let mut current = root.to_owned();
    for part in relative.components() {
        if !matches!(part, std::path::Component::Normal(_)) {
            return Ok(false);
        }
        current.push(part);
        if current.symlink_metadata()?.is_symlink() {
            return Ok(false);
        }
    }
    Ok(true)
}
