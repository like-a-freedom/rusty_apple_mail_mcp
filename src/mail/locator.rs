//! Locate .emlx message files on the filesystem.
//!
//! Apple Mail stores full message content in .emlx files outside the Envelope Index database.
//! The mapping from database ROWID to filesystem path is version- and account-type-dependent.
//!
//! This module implements a heuristic-based locator:
//! 1. Parse mailbox URL to derive a likely mailbox-relative path
//! 2. Probe nearby candidate directories first (cheap path-based heuristics)
//! 3. Index only the requested account mailbox
//! 4. Cache resolved `message_rowid` → `PathBuf` mappings in-memory

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use super::scoped_file::{ScopedFile, check_local_file_tree, is_single_file};

use crate::domain::{MailboxSegment, MailboxUrl};
use crate::mail::cache::{CacheKey, CacheRegistry, MailboxIndex};

/// Locate `.emlx` files on the filesystem with an injected cache.
///
/// Wraps a reference to a [`CacheRegistry`] so all lookups go through
/// the caller's cache rather than a global singleton.
pub struct EmlxLocator<'a> {
    registry: &'a CacheRegistry,
}

impl<'a> EmlxLocator<'a> {
    /// Create a new locator backed by the given cache registry.
    pub fn new(registry: &'a CacheRegistry) -> Self {
        Self { registry }
    }

    /// Locate the `.emlx` file for a given message.
    #[must_use]
    pub fn locate_emlx(
        &self,
        mail_dir: &Path,
        mail_version: &str,
        mailbox_url: &str,
        message_rowid: i64,
    ) -> Option<PathBuf> {
        self.locate_emlx_with_hints(
            mail_dir,
            mail_version,
            mailbox_url,
            message_rowid,
            &[message_rowid.to_string()],
            None,
        )
    }

    /// Locate the `.emlx` file using fast exact-path hints first, then a mailbox-local cached index.
    pub fn locate_emlx_with_hints(
        &self,
        mail_dir: &Path,
        mail_version: &str,
        mailbox_url: &str,
        message_rowid: i64,
        numeric_hints: &[String],
        message_id_header: Option<&str>,
    ) -> Option<PathBuf> {
        let request = Lookup::new(
            mail_dir.join(mail_version),
            mailbox_url,
            message_rowid,
            numeric_hints,
            message_id_header,
        );
        self.locate(request, LookupMode::Full, AccountLayout::Legacy)
            .ok()
            .flatten()
            .map(|message| message.file.path)
    }

    /// Locate the `.emlx` file using cache and direct-path heuristics only.
    ///
    /// This variant intentionally avoids recursive directory walking and is suitable
    /// for list/search operations where latency matters more than exhaustive lookup.
    #[must_use]
    pub fn locate_emlx_quick(
        &self,
        mail_dir: &Path,
        mail_version: &str,
        mailbox_url: &str,
        message_rowid: i64,
    ) -> Option<PathBuf> {
        self.locate_emlx_quick_with_hints(
            mail_dir,
            mail_version,
            mailbox_url,
            message_rowid,
            &[message_rowid.to_string()],
            None,
        )
    }

    /// Locate the `.emlx` file using fast hints and mailbox-local indexes only.
    ///
    /// This variant avoids recursive directory walking, making it suitable for list
    /// operations that still need reliable matching by `Message-ID` or alternate
    /// numeric stems.
    pub fn locate_emlx_quick_with_hints(
        &self,
        mail_dir: &Path,
        mail_version: &str,
        mailbox_url: &str,
        message_rowid: i64,
        numeric_hints: &[String],
        message_id_header: Option<&str>,
    ) -> Option<PathBuf> {
        let request = Lookup::new(
            mail_dir.join(mail_version),
            mailbox_url,
            message_rowid,
            numeric_hints,
            message_id_header,
        );
        self.locate(request, LookupMode::CachedHints, AccountLayout::Legacy)
            .ok()
            .flatten()
            .map(|message| message.file.path)
    }

    pub(crate) fn locate_row(
        &self,
        config: &crate::config::MailConfig,
        row: &crate::db::MessageRow,
        mode: LookupMode,
    ) -> std::io::Result<Option<LocatedMessage>> {
        let Some(url) = row.mailbox_url.as_deref() else {
            return Ok(None);
        };
        let hints = row
            .global_message_id
            .map(|id| id.to_string())
            .into_iter()
            .chain(row.message_id.iter().cloned())
            .collect::<Vec<_>>();
        let request = Lookup::new(
            config.mail_directory.join(&config.mail_version),
            url,
            row.rowid,
            &hints,
            row.message_id_header
                .as_deref()
                .filter(|id| is_header(id))
                .or(row.message_id.as_deref()),
        );
        // Index rows identify an exact account. A prefixed legacy directory
        // can itself belong to another account, even with identical headers.
        self.locate(request, mode, AccountLayout::Exact)
    }

    fn locate(
        &self,
        request: Lookup<'_>,
        mode: LookupMode,
        layout: AccountLayout,
    ) -> std::io::Result<Option<LocatedMessage>> {
        let root = &request.key.mail_root;
        let candidates = candidate_mailbox_directories(root, request.url, layout);
        for dir in candidates {
            let Some(host) = dir
                .strip_prefix(root)
                .ok()
                .and_then(|path| path.iter().next())
            else {
                continue;
            };
            if !is_local_file_tree(root, &dir) || !exact_entry(root, host)? {
                continue;
            }
            if let Some(candidate) = self.locate_in(&dir, &request, mode)? {
                // The cache and the caller each own the resolved path.
                self.registry
                    .insert_path(request.key, candidate.file.path.clone());
                return Ok(Some(candidate));
            }
        }
        Ok(None)
    }

    fn locate_in(
        &self,
        dir: &Path,
        request: &Lookup<'_>,
        mode: LookupMode,
    ) -> std::io::Result<Option<LocatedMessage>> {
        // A newly downloaded exact row wins over a cached header-only match.
        let direct_ids = match mode {
            LookupMode::CachedHints => &request.ids[..],
            // Do not commit to a weaker hint before a full scan for the exact row.
            LookupMode::Quick | LookupMode::Full => &request.ids[..1],
        };
        let numbered = direct_ids.iter().flat_map(|id| {
            find_candidate_in_mailbox_dir(dir, id)
                .into_iter()
                .chain(self.registry.lookup_mailbox_by_stem(dir, id))
        });
        let cached_path = self.registry.get_valid_path(&request.key).filter(|path| {
            super::parser::emlx_message_storage_id(path)
                .is_some_and(|stem| direct_ids.iter().any(|id| id == stem))
        });
        // The public hints-only helper can return a cached path. Production previews
        // require a numeric match because they cannot recheck mailbox-wide uniqueness.
        let cached_header = request
            .header
            .filter(|_| matches!(mode, LookupMode::CachedHints))
            .and_then(|id| self.lookup_mailbox_header_cached(dir, id));
        for path in numbered.chain(cached_path).chain(cached_header) {
            if let Some(full) = complete_sibling(dir, &path)?
                && let Some(found) = request.candidate(dir, &full)?
            {
                return Ok(Some(found));
            }
            if let Some(found) = request.candidate(dir, &path)? {
                return Ok(Some(found));
            }
        }
        if !matches!(mode, LookupMode::Full) {
            return Ok(None);
        }
        self.scan_mailbox(dir, request)
    }

    fn scan_mailbox(
        &self,
        dir: &Path,
        request: &Lookup<'_>,
    ) -> std::io::Result<Option<LocatedMessage>> {
        let mut index = build_mailbox_index(dir)?;
        let result = request.select_indexed(dir, &mut index)?;
        self.registry.insert_mailbox_index(dir.to_owned(), index);
        Ok(result)
    }

    fn lookup_mailbox_header_cached(
        &self,
        mailbox_dir: &Path,
        message_id_header: &str,
    ) -> Option<PathBuf> {
        self.registry
            .lookup_mailbox_by_header(mailbox_dir, &header_key(message_id_header))
    }
}
#[derive(Clone, Copy, Debug)]
pub(crate) enum LookupMode {
    Quick,
    CachedHints,
    Full,
}

#[derive(Debug)]
enum Identity {
    RowOnly,
    Headerless,
    MessageId(String),
}

impl Identity {
    fn accepts(&self, found: Option<String>) -> bool {
        match self {
            Self::RowOnly => true,
            Self::Headerless => found.is_none(),
            Self::MessageId(expected) => found.is_some_and(|id| header_key(&id) == *expected),
        }
    }
}

/// A scoped lookup includes the identity of the selected file across sync.
#[derive(Debug)]
pub(crate) struct LocatedMessage {
    pub(super) file: ScopedFile,
    identity: Identity,
}

impl LocatedMessage {
    fn inspect(root: &Path, path: &Path, identity: Identity) -> std::io::Result<Option<Self>> {
        let handle = fs::File::open(path)?;
        let metadata = handle.metadata()?;
        if !is_single_file(&metadata) {
            return Ok(None);
        }
        if !matches!(identity, Identity::RowOnly) && !identity.accepts(header_from_file(handle)?) {
            return Ok(None);
        }
        let file = ScopedFile::new(root, path, metadata);
        Ok(Some(Self { file, identity }))
    }

    pub(super) fn path(&self) -> &Path {
        &self.file.path
    }

    pub(super) fn matches(&self, message: &[u8]) -> std::io::Result<bool> {
        if matches!(self.identity, Identity::RowOnly) {
            return Ok(true);
        }
        let message = &message[..message.len().min(256 * 1024)];
        Ok(self.identity.accepts(read_message_id(message)?))
    }
}

#[derive(Debug)]
struct Lookup<'a> {
    key: CacheKey,
    url: &'a str,
    ids: Vec<String>,
    header: Option<&'a str>,
}

impl<'a> Lookup<'a> {
    fn new(
        root: PathBuf,
        url: &'a str,
        row: i64,
        hints: &[String],
        header: Option<&'a str>,
    ) -> Self {
        let header = header.filter(|id| is_header(id));
        let mut ids = vec![row.to_string()];
        for hint in hints {
            if header.is_some()
                && !hint.is_empty()
                && hint.bytes().all(|b| b.is_ascii_digit())
                && !ids.contains(hint)
            {
                ids.push(hint.to_owned());
            }
        }
        Self {
            key: CacheKey::new(root, row),
            url,
            ids,
            header,
        }
    }

    fn select_indexed(
        &self,
        dir: &Path,
        index: &mut MailboxIndex,
    ) -> std::io::Result<Option<LocatedMessage>> {
        // The stem cache is only a fast hint. A complete copy may belong
        // to an older message while the expected partial is still on disk.
        for id in &self.ids {
            for path in &index.header_candidates {
                if super::parser::emlx_message_storage_id(path) == Some(id.as_str())
                    && let Some(found) = self.candidate(dir, path)?
                {
                    return Ok(Some(found));
                }
            }
        }
        let Some(header) = self.header else {
            return Ok(None);
        };
        let key = header_key(header);
        let ambiguous = ensure_mailbox_headers(index, &key)?;
        if ambiguous {
            return Ok(None);
        }
        if let Some(path) = index.by_header.get(&key) {
            return self.candidate(dir, path);
        }
        match index.by_stem.get(&self.ids[0]) {
            Some(path) if index.headers_loaded && is_mailbox_message(dir, path) => {
                LocatedMessage::inspect(&self.key.mail_root, path, Identity::Headerless)
            }
            _ => Ok(None),
        }
    }

    fn candidate(&self, dir: &Path, path: &Path) -> std::io::Result<Option<LocatedMessage>> {
        if !is_mailbox_message(dir, path) {
            return Ok(None);
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let identity = match self.header {
            Some(id) => Identity::MessageId(header_key(id)),
            None if matches_candidate(name, &self.ids) => Identity::RowOnly,
            None => return Ok(None),
        };
        match LocatedMessage::inspect(&self.key.mail_root, path, identity) {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::InvalidData
                        | std::io::ErrorKind::UnexpectedEof
                ) =>
            {
                Ok(None)
            }
            result => result,
        }
    }
}

fn is_header(id: &str) -> bool {
    !id.is_empty() && !id.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Clone, Copy, Debug)]
enum AccountLayout {
    Exact,
    Legacy,
}

fn exact_entry(root: &Path, host: &std::ffi::OsStr) -> std::io::Result<bool> {
    for entry in fs::read_dir(root)? {
        if entry?.file_name() == host {
            return Ok(true);
        }
    }
    Ok(false)
}

fn header_key(value: &str) -> String {
    format!("<{}>", value.trim_matches(['<', '>']))
}

fn is_storage_directory(path: &Path) -> bool {
    path.file_name()
        .is_none_or(|name| !name.eq_ignore_ascii_case("Attachments"))
        && path
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("mbox"))
}

fn is_mailbox_message(dir: &Path, path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "Messages")
        && path.strip_prefix(dir).is_ok_and(|relative| {
            relative
                .iter()
                .all(|part| is_storage_directory(Path::new(part)))
        })
        && is_local_file_tree(dir, path)
        && path.is_file()
}

fn is_local_file_tree(root: &Path, path: &Path) -> bool {
    // A speculative locator candidate may legitimately be missing.
    check_local_file_tree(root, path).unwrap_or(false)
}

fn candidate_mailbox_directories(
    base_path: &Path,
    mailbox_url: &str,
    layout: AccountLayout,
) -> Vec<PathBuf> {
    let Some(parsed) = MailboxUrl::parse(mailbox_url) else {
        return Vec::new();
    };

    let mut roots = vec![base_path.join(parsed.account_host())];
    if matches!(layout, AccountLayout::Legacy)
        && parsed.account_host().contains('@')
        && mailbox_url.starts_with("imap://")
    {
        roots.push(base_path.join(format!("IMAP-{}", parsed.account_host())));
    }

    roots
        .into_iter()
        .map(|root| build_mailbox_path(root, parsed.segments()))
        .collect()
}

fn build_mailbox_path(mut mailbox_dir: PathBuf, segments: &[MailboxSegment]) -> PathBuf {
    for segment in segments {
        mailbox_dir.push(segment.mbox_dir_name());
    }
    mailbox_dir
}

fn file_name_candidates(candidate_id: &str) -> [String; 2] {
    [
        format!("{candidate_id}.emlx"),
        format!("{candidate_id}.partial.emlx"),
    ]
}

fn matches_candidate(file_name: &str, candidate_ids: &[String]) -> bool {
    candidate_ids.iter().any(|candidate_id| {
        let [emlx, partial] = file_name_candidates(candidate_id);
        file_name.eq_ignore_ascii_case(&emlx) || file_name.eq_ignore_ascii_case(&partial)
    })
}

fn storage_children(dir: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .filter(|path| is_storage_directory(path))
}

fn find_candidate_in_mailbox_dir(mailbox_dir: &Path, id: &str) -> Option<PathBuf> {
    let names = file_name_candidates(id);
    let probe = |dir: &Path| {
        let messages = dir.join("Messages");
        names.iter().map(|name| messages.join(name)).find(|path| {
            path.symlink_metadata()
                .is_ok_and(|meta| is_single_file(&meta))
        })
    };
    probe(mailbox_dir).or_else(|| {
        storage_children(mailbox_dir).find_map(|child| {
            if let Some(path) = probe(&child) {
                return Some(path);
            }
            let data = child.join("Data");
            if !data.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
                return None;
            }
            if let Some(segments) = hashed_data_bucket_segments(id)
                && let Some(path) = probe(&data.join(segments.iter().collect::<PathBuf>()))
            {
                return Some(path);
            }
            probe(&data).or_else(|| {
                storage_children(&data).find_map(|level| {
                    probe(&level)
                        .or_else(|| storage_children(&level).find_map(|bucket| probe(&bucket)))
                })
            })
        })
    })
}

fn hashed_data_bucket_segments(candidate_id: &str) -> Option<Vec<String>> {
    if !candidate_id.bytes().all(|byte| byte.is_ascii_digit()) || candidate_id.len() <= 3 {
        return None;
    }

    Some(
        candidate_id[..candidate_id.len() - 3]
            .chars()
            .rev()
            .map(|ch| ch.to_string())
            .collect(),
    )
}

fn complete_sibling(dir: &Path, path: &Path) -> std::io::Result<Option<PathBuf>> {
    if !is_partial(path) {
        return Ok(None);
    }
    let (Some(parent), Some(stem)) = (path.parent(), super::parser::emlx_message_storage_id(path))
    else {
        return Ok(None);
    };
    if !is_local_file_tree(dir, parent) {
        return Ok(None);
    }
    // Keep the on-disk spelling even on case-insensitive volumes.
    let full = format!("{stem}.emlx");
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        if entry.file_name().eq_ignore_ascii_case(&full) {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

fn build_mailbox_index(mailbox_dir: &Path) -> std::io::Result<MailboxIndex> {
    let mut index = MailboxIndex::default();
    for entry in WalkDir::new(mailbox_dir)
        .into_iter()
        .filter_entry(|entry| entry.depth() == 0 || is_storage_directory(entry.path()))
    {
        let entry = entry.map_err(std::io::Error::from)?;
        if !entry.file_type().is_file()
            || entry
                .path()
                .parent()
                .and_then(Path::file_name)
                .is_none_or(|name| name != "Messages")
        {
            continue;
        }
        if entry
            .path()
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("emlx"))
            && is_single_file(&entry.path().symlink_metadata()?)
        {
            index.header_candidates.push(entry.into_path());
        }
    }
    // A download can leave both variants on disk in either directory order.
    index
        .header_candidates
        .sort_unstable_by_key(|path| is_partial(path));
    for path in &index.header_candidates {
        if let Some(stem) = super::parser::emlx_message_storage_id(path) {
            index
                .by_stem
                .entry(stem.to_owned())
                .or_insert_with(|| path.to_owned());
        }
    }
    Ok(index)
}

fn is_partial(path: &Path) -> bool {
    path.file_stem()
        .and_then(|stem| Path::new(stem).extension())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("partial"))
}

fn ensure_mailbox_headers(index: &mut MailboxIndex, wanted: &str) -> std::io::Result<bool> {
    let mut duplicates = std::collections::HashSet::new();
    let mut failure = None;
    index.headers_loaded = true;
    for path in &index.header_candidates {
        match extract_message_id_header_uncached(path) {
            Ok(Some(header)) => {
                use std::collections::hash_map::Entry;
                match index.by_header.entry(header_key(&header)) {
                    Entry::Vacant(slot) => {
                        slot.insert(path.to_owned());
                    }
                    Entry::Occupied(slot) if !same_storage_file(slot.get(), path) => {
                        duplicates.insert(slot.key().to_owned());
                    }
                    Entry::Occupied(_) => {}
                }
            }
            Ok(None) => {}
            Err(error) => {
                // Incomplete enumeration cannot establish that an exact-row
                // headerless fallback is the only possible match.
                index.headers_loaded = false;
                if !matches!(
                    error.kind(),
                    std::io::ErrorKind::InvalidData
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::NotFound
                ) {
                    failure.get_or_insert(error);
                }
            }
        }
    }
    index.by_header.retain(|key, _| !duplicates.contains(key));
    if let Some(error) = failure
        && !index.by_header.contains_key(wanted)
    {
        return Err(error);
    }
    Ok(duplicates.contains(wanted))
}

// A partial download and its complete sibling share one storage location.
fn same_storage_file(a: &Path, b: &Path) -> bool {
    a == b
        || (a.parent() == b.parent()
            && is_partial(a) != is_partial(b)
            && super::parser::emlx_message_storage_id(a)
                == super::parser::emlx_message_storage_id(b))
}

// A headerless message is usable by row ID only after reading the entire header block.
fn extract_message_id_header_uncached(path: &Path) -> std::io::Result<Option<String>> {
    if !is_single_file(&path.symlink_metadata()?) {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    header_from_file(fs::File::open(path)?)
}

fn header_from_file(file: fs::File) -> std::io::Result<Option<String>> {
    let mut reader = BufReader::new(std::io::Read::take(file, 256 * 1024));
    let mut line = String::new();
    reader.read_line(&mut line)?;
    read_message_id(reader)
}

fn read_message_id(mut reader: impl BufRead) -> std::io::Result<Option<String>> {
    let mut line = String::new();
    let mut value: Option<String> = None;
    let mut continuing = false;
    loop {
        line.clear();
        reader.read_line(&mut line)?;
        if !line.ends_with('\n') {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if matches!(line.as_str(), "\n" | "\r\n") {
            return Ok(value);
        }
        if line.starts_with([' ', '\t']) {
            if continuing && let Some(id) = &mut value {
                id.push_str(line.trim());
            }
            continue;
        }
        continuing = false;
        if let Some((name, id)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("Message-ID")
        {
            if value.is_some() {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            value = Some(id.trim().to_owned());
            continuing = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use tempfile::TempDir;

    fn test_registry() -> CacheRegistry {
        CacheRegistry::new()
    }

    #[cfg(unix)]
    #[test]
    fn headerless_scan_keeps_the_file_identity_seen_during_selection() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("INBOX.mbox");
        fs::create_dir_all(dir.join("Messages")).expect("mailbox");
        let path = dir.join("Messages/1.emlx");
        let text = "Content-Type: text/plain\n\nBody";
        fs::write(&path, format!("{}\n{text}", text.len())).expect("write");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let request = Lookup::new(
            home.path().to_owned(),
            "imap://a/INBOX",
            1,
            &[],
            Some("msg1@mail"),
        );
        let matched = locator
            .scan_mailbox(&dir, &request)
            .expect("scan")
            .expect("match");
        let replacement = home.path().join("replacement");
        fs::copy(&path, &replacement).expect("copy");
        fs::rename(replacement, &path).expect("replace");
        assert!(matched.file.open().is_err());
    }

    #[test]
    fn both_lookup_modes_recheck_identity_after_a_cache_hit() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let path = dir.join("1.emlx");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let full = || {
            locator.locate_emlx_with_hints(
                home.path(),
                "V10",
                "imap://a/INBOX",
                1,
                &[],
                Some("<one@mail>"),
            )
        };
        fs::write(&path, "24\nMessage-ID: <one@mail>\n\n").expect("first");
        assert_eq!(full().as_ref(), Some(&path));
        fs::create_dir_all(home.path().join("V10/b/INBOX.mbox")).expect("other mailbox");
        assert!(
            locator
                .locate_emlx(home.path(), "V10", "imap://b/INBOX", 1)
                .is_none()
        );
        assert!(
            locator
                .locate_emlx_quick(home.path(), "V10", "imap://b/INBOX", 1)
                .is_none()
        );
        fs::write(&path, "24\nMessage-ID: <two@mail>\n\n").expect("replacement");
        assert!(full().is_none());
        assert!(
            locator
                .locate_emlx_quick_with_hints(
                    home.path(),
                    "V10",
                    "imap://a/INBOX",
                    1,
                    &[],
                    Some("<one@mail>")
                )
                .is_none()
        );
    }

    #[test]
    fn both_modes_reject_incomplete_or_conflicting_headers() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let url = "imap://a/INBOX";
        for headers in [
            "Message-ID : <other@mail>\n\n".to_owned(),
            "X: a\n".repeat(205) + "Message-ID: <other@mail>\n\n",
            "X: ".to_owned() + &"a".repeat(262144) + "\n\n",
        ] {
            fs::write(dir.join("1.emlx"), format!("{}\n{headers}", headers.len())).expect("write");
            let id = Some("<one@mail>");
            assert!(
                locator
                    .locate_emlx_with_hints(home.path(), "V10", url, 1, &[], id)
                    .is_none()
            );
            assert!(
                locator
                    .locate_emlx_quick_with_hints(home.path(), "V10", url, 1, &[], id)
                    .is_none()
            );
        }
    }

    #[test]
    fn lookup_rejects_case_aliases_and_unverified_numeric_hints() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("V10/ACCOUNT/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        fs::write(dir.join("2.emlx"), "1\n\n").expect("write");
        assert_eq!(
            locator.locate_emlx(home.path(), "V10", "imap://account/INBOX", 2),
            None
        );
        let url = "imap://ACCOUNT/INBOX";
        let hints = ["2".to_string()];
        assert_eq!(
            locator.locate_emlx_with_hints(home.path(), "V10", url, 1, &hints, None),
            None
        );
        assert_eq!(
            locator.locate_emlx_quick_with_hints(
                home.path(),
                "V10",
                url,
                2,
                &[],
                Some("other@mail")
            ),
            None
        );
    }

    #[test]
    fn full_lookup_refreshes_missing_and_replaced_headers_after_sync() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let lookup = || {
            locator.locate_emlx_with_hints(
                home.path(),
                "V10",
                "imap://a/INBOX",
                1,
                &[],
                Some("<one@mail>"),
            )
        };
        assert_eq!(lookup(), None);
        let first = dir.join("5.emlx");
        let second = dir.join("6.emlx");
        let message = "24\nMessage-ID: <one@mail>\n\n";
        fs::write(&first, message).expect("new message");
        assert_eq!(lookup().as_ref(), Some(&first));
        fs::write(&first, "24\nMessage-ID: <two@mail>\n\n").expect("reuse");
        fs::write(&second, message).expect("moved message");
        assert_eq!(lookup(), Some(second));
    }

    #[test]
    fn header_lookup_accepts_unbracketed_index_ids() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let path = dir.join("5.emlx");
        fs::write(&path, "24\nMessage-ID: <one@mail>\n\n").expect("write");
        let result = locator.locate_emlx_with_hints(
            home.path(),
            "V10",
            "imap://a/INBOX",
            1,
            &[],
            Some("one@mail"),
        );
        assert_eq!(result, Some(path));
    }

    #[test]
    fn mailbox_lookup_excludes_nested_mailboxes_and_saved_attachments() {
        let home = TempDir::new().expect("home");
        let parent = home.path().join("V10/a/INBOX.mbox");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        for child in ["Other.mbox/Messages", "Attachments/8/1"] {
            let dir = parent.join(child);
            fs::create_dir_all(&dir).expect("mailbox");
            fs::write(dir.join("1.emlx"), "24\nMessage-ID: <one@mail>\n\n").expect("write");
            assert!(
                locator
                    .locate_emlx_quick(home.path(), "V10", "imap://a/INBOX", 1)
                    .is_none()
            );
            assert!(
                locator
                    .locate_emlx(home.path(), "V10", "imap://a/INBOX", 1)
                    .is_none()
            );
            fs::remove_dir_all(&dir).expect("remove fixture");
        }
    }

    #[test]
    fn cached_header_match_beats_headerless_rowid() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let url = "imap://a/INBOX";
        let id = Some("<one@mail>");
        let right = dir.join("5.emlx");
        fs::write(dir.join("1.emlx"), "1\n\n").expect("write");
        fs::write(&right, "24\nMessage-ID: <one@mail>\n\n").expect("write");
        assert_eq!(
            locator
                .locate_emlx_with_hints(home.path(), "V10", url, 1, &[], id)
                .as_ref(),
            Some(&right)
        );

        assert_eq!(
            locator.locate_emlx_quick_with_hints(home.path(), "V10", url, 1, &[], id),
            Some(right)
        );
    }

    #[test]
    fn locate_emlx_finds_file_in_mbox_structure() {
        let temp_dir = TempDir::new().unwrap();
        let mail_dir = temp_dir.path();
        let mail_version = "V10";
        let base_path = mail_dir.join(mail_version);

        let uuid_dir = base_path.join("AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA");
        let messages_dir = uuid_dir.join("INBOX.mbox").join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();

        let emlx_path = messages_dir.join("42.emlx");
        File::create(&emlx_path).unwrap();

        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx(
            mail_dir,
            mail_version,
            "imap://AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA/INBOX",
            42,
        );

        assert!(result.is_some());
        assert_eq!(result.unwrap(), emlx_path);
    }

    #[test]
    fn locate_emlx_returns_none_for_missing_file() {
        let temp_dir = TempDir::new().unwrap();
        let mail_dir = temp_dir.path();
        let mail_version = "V10";

        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx(
            mail_dir,
            mail_version,
            "imap://AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA/INBOX",
            999,
        );

        assert!(result.is_none());
    }

    #[test]
    fn cache_is_namespaced_by_mail_root() {
        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();

        let first_messages = first
            .path()
            .join("V10")
            .join("AAAA")
            .join("INBOX.mbox")
            .join("Messages");
        let second_messages = second
            .path()
            .join("V10")
            .join("BBBB")
            .join("INBOX.mbox")
            .join("Messages");

        fs::create_dir_all(&first_messages).unwrap();
        fs::create_dir_all(&second_messages).unwrap();
        let first_file = first_messages.join("42.emlx");
        let second_file = second_messages.join("42.emlx");
        File::create(&first_file).unwrap();
        File::create(&second_file).unwrap();

        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let first_result = locator.locate_emlx(first.path(), "V10", "imap://AAAA/INBOX", 42);
        let second_result = locator.locate_emlx(second.path(), "V10", "imap://BBBB/INBOX", 42);

        assert_eq!(first_result.unwrap(), first_file);
        assert_eq!(second_result.unwrap(), second_file);
    }

    #[test]
    fn locate_emlx_quick_uses_direct_path_without_recursive_scan() {
        let temp_dir = TempDir::new().unwrap();
        let mail_dir = temp_dir.path();
        let base_path = mail_dir.join("V10");
        let uuid_dir = base_path.join("AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA");
        let messages_dir = uuid_dir.join("Inbox.mbox").join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();

        let emlx_path = messages_dir.join("7.emlx");
        File::create(&emlx_path).unwrap();

        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx_quick(
            mail_dir,
            "V10",
            "ews://AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA/Inbox",
            7,
        );
        assert_eq!(result, Some(emlx_path));
    }

    #[test]
    fn locate_emlx_prefers_account_specific_directory_hint() {
        let temp_dir = TempDir::new().unwrap();
        let mail_dir = temp_dir.path();
        let base_path = mail_dir.join("V10");

        let wrong_messages = base_path
            .join("other-account")
            .join("Inbox.mbox")
            .join("Messages");
        let right_messages = base_path
            .join("account-b")
            .join("Inbox.mbox")
            .join("Messages");
        fs::create_dir_all(&wrong_messages).unwrap();
        fs::create_dir_all(&right_messages).unwrap();
        let wrong_file = wrong_messages.join("9.emlx");
        let right_file = right_messages.join("9.emlx");
        File::create(&wrong_file).unwrap();
        File::create(&right_file).unwrap();

        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx(mail_dir, "V10", "ews://account-b/Inbox", 9);
        assert_eq!(result, Some(right_file));
    }

    #[test]
    fn locate_emlx_finds_message_in_nested_mailbox_path() {
        let temp_dir = TempDir::new().unwrap();
        let mail_dir = temp_dir.path();
        let messages_dir = mail_dir
            .join("V10")
            .join("account-b")
            .join("Inbox.mbox")
            .join("Internal services.mbox")
            .join("Confluence.mbox")
            .join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();

        let emlx_path = messages_dir.join("194184.emlx");
        File::create(&emlx_path).unwrap();

        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx(
            mail_dir,
            "V10",
            "ews://account-b/Inbox/Internal%20services/Confluence",
            194184,
        );

        assert_eq!(result, Some(emlx_path));
    }

    #[test]
    fn locate_emlx_finds_message_in_uuid_data_subtree_for_nested_mailbox() {
        let temp_dir = TempDir::new().unwrap();
        let mail_dir = temp_dir.path();
        let messages_dir = mail_dir
            .join("V10")
            .join("account-b")
            .join("Inbox.mbox")
            .join("Internal services.mbox")
            .join("Confluence.mbox")
            .join("UUID-1234")
            .join("Data")
            .join("4")
            .join("8")
            .join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();

        let emlx_path = messages_dir.join("194184.emlx");
        File::create(&emlx_path).unwrap();

        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx(
            mail_dir,
            "V10",
            "ews://account-b/Inbox/Internal%20services/Confluence",
            194184,
        );

        assert_eq!(result, Some(emlx_path));
    }

    #[test]
    fn locate_emlx_quick_finds_message_in_three_level_uuid_data_subtree() {
        let temp_dir = TempDir::new().unwrap();
        let mail_dir = temp_dir.path();
        let messages_dir = mail_dir
            .join("V10")
            .join("account-b")
            .join("Inbox.mbox")
            .join("Internal services.mbox")
            .join("TFS.mbox")
            .join("UUID-1234")
            .join("Data")
            .join("4")
            .join("9")
            .join("1")
            .join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();

        let emlx_path = messages_dir.join("194418.emlx");
        File::create(&emlx_path).unwrap();

        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx_quick(
            mail_dir,
            "V10",
            "ews://account-b/Inbox/Internal%20services/TFS",
            194418,
        );

        assert_eq!(result, Some(emlx_path));
    }

    #[test]
    fn locate_emlx_with_hints_matches_by_message_id_header_when_filename_differs() {
        let temp_dir = TempDir::new().unwrap();
        let mail_dir = temp_dir.path();
        let messages_dir = mail_dir
            .join("V10")
            .join("account-b")
            .join("Inbox.mbox")
            .join("Internal services.mbox")
            .join("Confluence.mbox")
            .join("UUID-1234")
            .join("Data")
            .join("4")
            .join("8")
            .join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();

        let emlx_path = messages_dir.join("79665.emlx");
        fs::write(
            &emlx_path,
            concat!(
                "121\n",
                "Message-ID: <confluence@example.com>\n",
                "Subject: Nested\n",
                "\n",
                "Body\n"
            ),
        )
        .unwrap();

        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx_with_hints(
            mail_dir,
            "V10",
            "ews://account-b/Inbox/Internal%20services/Confluence",
            194184,
            &["194184".to_string(), "99974".to_string()],
            Some("<confluence@example.com>"),
        );

        assert_eq!(result, Some(emlx_path));
    }

    #[test]
    fn locate_emlx_with_hints_prefers_message_id_header_over_wrong_numeric_hint() {
        let temp_dir = TempDir::new().unwrap();
        let mail_dir = temp_dir.path();
        let messages_dir = mail_dir
            .join("V10")
            .join("account-b")
            .join("Inbox.mbox")
            .join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();

        let wrong_numeric_file = messages_dir.join("99974.emlx");
        fs::write(
            &wrong_numeric_file,
            concat!(
                "105\n",
                "Message-ID: <wrong@example.com>\n",
                "Subject: Wrong\n",
                "\n",
                "Wrong body\n"
            ),
        )
        .unwrap();

        let correct_header_file = messages_dir.join("79665.emlx");
        fs::write(
            &correct_header_file,
            concat!(
                "123\n",
                "Message-ID: <right@example.com>\n",
                "Subject: Correct\n",
                "\n",
                "Correct body\n"
            ),
        )
        .unwrap();

        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx_with_hints(
            mail_dir,
            "V10",
            "ews://account-b/Inbox",
            194184,
            &["194184".to_string(), "99974".to_string()],
            Some("<right@example.com>"),
        );

        assert_eq!(result, Some(correct_header_file));
    }

    #[test]
    fn locate_emlx_quick_with_hints_does_not_build_mailbox_index_on_cache_miss() {
        let temp_dir = TempDir::new().unwrap();
        let mail_dir = temp_dir.path();
        let messages_dir = mail_dir
            .join("V10")
            .join("account-b")
            .join("Inbox.mbox")
            .join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();

        let indexed_only_file = messages_dir.join("79665.emlx");
        fs::write(
            &indexed_only_file,
            concat!(
                "123\n",
                "Message-ID: <right@example.com>\n",
                "Subject: Correct\n",
                "\n",
                "Correct body\n"
            ),
        )
        .unwrap();

        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx_quick_with_hints(
            mail_dir,
            "V10",
            "ews://account-b/Inbox",
            194184,
            &["194184".to_string(), "99974".to_string()],
            Some("<right@example.com>"),
        );

        assert_eq!(result, None);
    }

    #[test]
    fn build_mailbox_index_defers_message_id_headers_until_needed() {
        let temp_dir = TempDir::new().unwrap();
        let mailbox_dir = temp_dir.path().join("Inbox.mbox");
        let messages_dir = mailbox_dir.join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();

        let emlx_path = messages_dir.join("79665.emlx");
        fs::write(
            &emlx_path,
            concat!(
                "123\n",
                "Message-ID: <lazy@example.com>\n",
                "Subject: Lazy\n",
                "\n",
                "Body\n"
            ),
        )
        .unwrap();

        let index = build_mailbox_index(&mailbox_dir).expect("mailbox index");

        assert_eq!(index.by_stem.get("79665"), Some(&emlx_path));
        assert!(
            index.by_header.is_empty(),
            "expected header map to be empty until explicitly requested"
        );
    }

    #[test]
    fn lookup_mailbox_header_populates_cached_headers_lazily() {
        let temp_dir = TempDir::new().unwrap();
        let mailbox_dir = temp_dir.path().join("Inbox.mbox");
        let messages_dir = mailbox_dir.join("Messages");
        fs::create_dir_all(&messages_dir).unwrap();

        let emlx_path = messages_dir.join("79665.emlx");
        fs::write(
            &emlx_path,
            concat!(
                "123\n",
                "Message-ID: <lazy-cache@example.com>\n",
                "Subject: Lazy cache\n",
                "\n",
                "Body\n"
            ),
        )
        .unwrap();

        let registry = test_registry();
        let index = build_mailbox_index(&mailbox_dir).expect("mailbox index");
        registry.insert_mailbox_index(mailbox_dir.clone(), index);

        let locator = EmlxLocator::new(&registry);

        assert_eq!(
            locator.lookup_mailbox_header_cached(&mailbox_dir, "<lazy-cache@example.com>"),
            None,
            "header should not be available before lazy hydration"
        );

        assert_eq!(
            locator
                .scan_mailbox(
                    &mailbox_dir,
                    &Lookup::new(
                        temp_dir.path().to_owned(),
                        "imap://test/Inbox",
                        1,
                        &[],
                        Some("<lazy-cache@example.com>")
                    )
                )
                .expect("scan")
                .map(|located| located.file.path),
            Some(emlx_path.clone())
        );

        let cached = registry
            .get_mailbox_index(&mailbox_dir)
            .expect("cached mailbox index");
        assert_eq!(
            cached.by_header.get("<lazy-cache@example.com>"),
            Some(&emlx_path)
        );
    }

    #[test]
    fn hashed_data_bucket_segments_computes_correctly() {
        let segments = hashed_data_bucket_segments("194184");
        assert_eq!(
            segments,
            Some(vec!["4".to_string(), "9".to_string(), "1".to_string()])
        );

        let segments = hashed_data_bucket_segments("79665");
        assert_eq!(segments, Some(vec!["9".to_string(), "7".to_string()]));

        let segments = hashed_data_bucket_segments("1234567");
        assert_eq!(
            segments,
            Some(vec![
                "4".to_string(),
                "3".to_string(),
                "2".to_string(),
                "1".to_string()
            ])
        );

        let segments = hashed_data_bucket_segments("123");
        assert!(segments.is_none());

        let segments = hashed_data_bucket_segments("abc123");
        assert!(segments.is_none());
    }

    #[test]
    fn file_name_candidates_includes_partial_emlx() {
        let candidates = file_name_candidates("42");
        assert_eq!(candidates[0], "42.emlx");
        assert_eq!(candidates[1], "42.partial.emlx");

        let candidates = file_name_candidates("194184");
        assert_eq!(candidates[0], "194184.emlx");
        assert_eq!(candidates[1], "194184.partial.emlx");
    }

    #[test]
    fn locate_emlx_returns_none_for_missing_mailbox_url() {
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx(temp_dir.path(), "V10", "", 42);
        assert!(result.is_none());
    }

    #[test]
    fn locate_emlx_with_hints_handles_empty_hints() {
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx_with_hints(
            temp_dir.path(),
            "V10",
            "imap://test/INBOX",
            42,
            &[],
            None,
        );
        assert!(result.is_none());
    }

    #[test]
    fn locate_emlx_quick_with_empty_numeric_hints() {
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx_quick(temp_dir.path(), "V10", "imap://test/INBOX", 42);
        assert!(result.is_none());
    }

    #[test]
    fn cache_key_hash_and_eq_work_correctly() {
        let key1 = CacheKey {
            mail_root: PathBuf::from("/mail"),
            message_rowid: 42,
        };
        let key2 = CacheKey {
            mail_root: PathBuf::from("/mail"),
            message_rowid: 42,
        };
        let key3 = CacheKey {
            mail_root: PathBuf::from("/mail"),
            message_rowid: 43,
        };

        assert_eq!(key1, key2);
        assert_ne!(key1, key3);
    }

    #[test]
    fn mailbox_index_default() {
        let index = MailboxIndex::default();
        assert!(index.by_header.is_empty());
        assert!(index.by_stem.is_empty());
        assert!(index.header_candidates.is_empty());
        assert!(!index.headers_loaded);
    }

    #[test]
    fn locate_emlx_when_account_dir_uses_fallback_name_then_finds_message() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mail_version = "V10";
        let account_dir = "IMAP-test@example.com";
        let message_rowid = 999;

        let messages_dir = temp_dir
            .path()
            .join(mail_version)
            .join(account_dir)
            .join("INBOX.mbox")
            .join("Messages");
        std::fs::create_dir_all(&messages_dir).unwrap();

        let emlx_path = messages_dir.join(format!("{message_rowid}.emlx"));
        let emlx_content = "100\nFrom: test@example.com\n\nBody".to_string();
        std::fs::write(&emlx_path, emlx_content).unwrap();

        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.locate_emlx(
            temp_dir.path(),
            mail_version,
            "imap://test@example.com/INBOX",
            message_rowid,
        );

        assert_eq!(result, Some(emlx_path));
    }

    #[test]
    fn build_mailbox_path_when_nested_with_percent_literal_then_does_not_double_decode() {
        let parsed = MailboxUrl::parse("imap://account-a/%C3%89quipe/Notes%2520finales")
            .expect("valid mailbox URL");
        let built = build_mailbox_path(PathBuf::from("/mail/V10/account-a"), parsed.segments());
        assert_eq!(
            built,
            PathBuf::from("/mail/V10/account-a/Équipe.mbox/Notes%20finales.mbox")
        );
    }

    #[test]
    fn candidate_mailbox_directories_when_url_is_invalid_then_returns_empty() {
        let temp_dir = tempfile::tempdir().unwrap();
        for url in [
            "",
            "imap://account-a/%FF",
            "imap://account-a/one%2Ftwo",
            "imap://../INBOX",
        ] {
            assert!(
                candidate_mailbox_directories(temp_dir.path(), url, AccountLayout::Exact)
                    .is_empty(),
                "expected no candidates for invalid URL: {url}"
            );
        }
    }

    #[test]
    fn candidate_mailbox_directories_when_multiple_roots_exist_then_only_uses_account_host() {
        let temp_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp_dir.path().join("account-a")).unwrap();
        fs::create_dir_all(temp_dir.path().join("other-account")).unwrap();

        let candidates = candidate_mailbox_directories(
            temp_dir.path(),
            "imap://account-a/Sent%20Items",
            AccountLayout::Exact,
        );
        assert_eq!(
            candidates.first(),
            Some(&temp_dir.path().join("account-a").join("Sent Items.mbox"))
        );
        assert!(
            !candidates.contains(
                &temp_dir
                    .path()
                    .join("other-account")
                    .join("Sent Items.mbox")
            )
        );
    }

    #[test]
    fn locate_emlx_handles_nonexistent_mailbox() {
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result =
            locator.locate_emlx(temp_dir.path(), "V10", "imap://test/NonExistentMailbox", 42);
        assert!(result.is_none());
    }

    #[test]
    fn build_mailbox_index_handles_empty_directory() {
        let temp_dir = tempfile::tempdir().unwrap();
        let index = build_mailbox_index(temp_dir.path());
        let index = index.expect("read empty mailbox");
        assert!(index.by_header.is_empty());
        assert!(index.by_stem.is_empty());
        assert!(!index.headers_loaded);
    }

    #[test]
    fn lookup_mailbox_header_cached_handles_missing_index() {
        let temp_dir = tempfile::tempdir().unwrap();
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let result = locator.lookup_mailbox_header_cached(temp_dir.path(), "<test@example.com>");
        assert!(result.is_none());
    }

    #[test]
    fn hashed_data_bucket_segments_handles_edge_cases() {
        assert!(hashed_data_bucket_segments("").is_none());
        assert!(hashed_data_bucket_segments("1").is_none());
        assert!(hashed_data_bucket_segments("12").is_none());
        assert!(hashed_data_bucket_segments("123").is_none());
        assert_eq!(
            hashed_data_bucket_segments("1234"),
            Some(vec!["1".to_string()])
        );
        assert_eq!(
            hashed_data_bucket_segments("12345"),
            Some(vec!["2".to_string(), "1".to_string()])
        );
    }
    #[test]
    fn incomplete_scan_never_returns_an_unverified_body() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        fs::write(dir.join("1.emlx"), "1\n\n").expect("headerless");
        fs::write(dir.join("7.emlx"), "24\nMessage-ID: <one@mail>").expect("truncated");
        assert!(
            locator
                .locate_emlx_with_hints(
                    home.path(),
                    "V10",
                    "imap://a/INBOX",
                    1,
                    &[],
                    Some("one@mail")
                )
                .is_none()
        );
    }

    #[test]
    fn full_file_supersedes_cached_partial_after_sync() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let lookup = || {
            locator.locate_emlx_with_hints(
                home.path(),
                "V10",
                "imap://a/INBOX",
                1,
                &[],
                Some("one@mail"),
            )
        };
        let partial = dir.join("7.partial.emlx");
        let full = dir.join("7.EmLx");
        let content = "24\nMessage-ID: <one@mail>\n\n";
        fs::write(&partial, content).expect("partial");
        assert_eq!(lookup().as_ref(), Some(&partial));
        fs::write(&full, "24\nMessage-ID: <two@mail>\n\n").expect("unrelated file");
        assert_eq!(lookup(), Some(partial));
        fs::write(&full, content).expect("sync");
        assert_eq!(lookup(), Some(full));
    }
    #[test]
    fn mixed_case_extensions_participate_in_header_matching() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let full = dir.join("7.EMLX");
        fs::write(dir.join("1.emlx"), "1\n\n").expect("headerless");
        fs::write(&full, "24\nMessage-ID: <one@mail>\n\n").expect("full");
        assert_eq!(
            locator.locate_emlx_with_hints(
                home.path(),
                "V10",
                "imap://a/INBOX",
                1,
                &[],
                Some("one@mail")
            ),
            Some(full)
        );
    }

    #[test]
    fn exact_row_match_beats_a_cached_copy_with_the_same_message_id() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let lookup = |row| {
            locator.locate_emlx_with_hints(
                home.path(),
                "V10",
                "imap://a/INBOX",
                row,
                &[],
                Some("shared@mail"),
            )
        };
        let first = dir.join("7.emlx");
        let second = dir.join("8.emlx");
        fs::write(&first, "31\nMessage-ID: <shared@mail>\n\nleft").expect("first");
        assert_eq!(lookup(8).as_ref(), Some(&first));
        fs::write(&second, "32\nMessage-ID: <shared@mail>\n\nright").expect("second");
        assert_eq!(lookup(8).as_ref(), Some(&second));
        assert_eq!(lookup(7).as_ref(), Some(&first));
        assert_eq!(
            locator.locate_emlx_quick_with_hints(
                home.path(),
                "V10",
                "imap://a/INBOX",
                8,
                &[],
                Some("shared@mail")
            ),
            Some(second)
        );
    }

    #[test]
    fn ambiguous_header_without_a_matching_stem_never_selects_an_arbitrary_copy() {
        let home = TempDir::new().expect("home");
        let root = home.path().join("V10/a/INBOX.mbox");
        for id in ["7", "8"] {
            let dir = root.join(id).join("Messages");
            fs::create_dir_all(&dir).expect("mailbox");
            fs::write(
                dir.join(format!("{id}.emlx")),
                "28\nMessage-ID: <shared@mail>\n\nA",
            )
            .expect("duplicate");
        }
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let url = "imap://a/INBOX";
        let id = Some("shared@mail");
        assert!(
            locator
                .locate_emlx_with_hints(home.path(), "V10", url, 1, &[], id)
                .is_none()
        );
        assert!(
            locator
                .locate_emlx_quick_with_hints(home.path(), "V10", url, 1, &[], id)
                .is_none()
        );
        assert_eq!(
            locator.locate_emlx_with_hints(home.path(), "V10", url, 7, &[], id),
            Some(root.join("7/Messages/7.emlx"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn unrelated_alias_does_not_invalidate_headerless_lookup() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let path = dir.join("1.emlx");
        fs::write(&path, "1\n\n").expect("headerless");
        let other = home.path().join("outside");
        fs::write(&other, "1\n\n").expect("other");
        fs::hard_link(other, dir.join("2.emlx")).expect("alias");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let found = locator.locate_emlx_with_hints(
            home.path(),
            "V10",
            "imap://a/INBOX",
            1,
            &[],
            Some("msg@mail"),
        );
        assert_eq!(found, Some(path));
    }

    #[cfg(unix)]
    #[test]
    fn linked_full_copy_cannot_hide_a_local_partial_message() {
        let home = TempDir::new().expect("home");
        let dir = home.path().join("V10/a/INBOX.mbox/Messages");
        fs::create_dir_all(&dir).expect("mailbox");
        let local = dir.join("1.partial.emlx");
        fs::write(&local, "1\n\n").expect("partial");
        let other = home.path().join("outside");
        fs::write(&other, "1\n\n").expect("other");
        fs::hard_link(other, dir.join("1.emlx")).expect("alias");
        let registry = test_registry();
        let locator = EmlxLocator::new(&registry);
        let url = "imap://a/INBOX";
        assert_eq!(
            locator
                .locate_emlx_quick(home.path(), "V10", url, 1)
                .as_ref(),
            Some(&local)
        );
        assert_eq!(locator.locate_emlx(home.path(), "V10", url, 1), Some(local));
    }
}
