//! File and payload change detection for content windows.

/// Compute a weak source revision from file metadata.
///
/// Combines file size and modification time into a simple string that changes
/// when the source content changes. Not cryptographic — just a weak change detector.
pub fn compute_source_revision(
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    extraction_version: &str,
) -> String {
    format!("{size}:{mtime_secs}.{mtime_nanos}:{extraction_version}")
}

pub(crate) fn file_source_revision(
    metadata: &std::fs::Metadata,
    extraction_version: &str,
) -> Result<String, crate::error::MailMcpError> {
    let modified = metadata
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| crate::error::MailMcpError::Config(error.to_string()))?;
    Ok(compute_source_revision(
        metadata.len(),
        modified.as_secs(),
        modified.subsec_nanos(),
        extraction_version,
    ))
}

/// Weak payload identity for continuation, including externally stored attachments.
/// This is a change detector, never an authorization token.
pub(crate) fn payload_revision(
    content: &[u8],
    source: &str,
    item: &str,
    representation: &str,
) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    // Identical bytes can belong to distinct attachments or use different extractors.
    (item, representation, content).hash(&mut hasher);
    format!("{source}:{:016x}", hasher.finish())
}
