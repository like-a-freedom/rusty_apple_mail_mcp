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
        self.locate(request, LookupMode::Full)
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
        self.locate(request, LookupMode::Quick)
    }

    pub(crate) fn locate_row(
        &self,
        config: &crate::config::MailConfig,
        row: &crate::db::MessageRow,
        mode: LookupMode,
    ) -> Option<PathBuf> {
        let hints = row
            .global_message_id
            .map(|id| id.to_string())
            .into_iter()
            .chain(row.message_id.iter().cloned())
            .collect::<Vec<_>>();
        let request = Lookup::new(
            config.mail_directory.join(&config.mail_version),
            row.mailbox_url.as_deref()?,
            row.rowid,
            &hints,
            row.message_id_header
                .as_deref()
                .or(row.message_id.as_deref()),
        );
        self.locate(request, mode)
    }

    fn locate(&self, request: Lookup<'_>, mode: LookupMode) -> Option<PathBuf> {
        for dir in candidate_mailbox_directories(&request.key.mail_root, request.url) {
            if !is_local_file_tree(&request.key.mail_root, &dir) {
                continue;
            }
            if let Some(path) = self.locate_in(&dir, &request, mode) {
                // The cache and the caller each own the resolved path.
                self.registry.insert_path(request.key, path.clone());
                return Some(path);
            }
        }
        None
    }

    fn locate_in(&self, dir: &Path, request: &Lookup<'_>, mode: LookupMode) -> Option<PathBuf> {
        let valid = |path: &PathBuf| request.accepts(dir, path);
        if let Some(header) = request.header
            && let Some(path) = self.lookup_mailbox_header_cached(dir, header).filter(valid)
        {
            return Some(path);
        }
        if let Some(path) = self.registry.get_valid_path(&request.key).filter(valid) {
            return Some(path);
        }
        for id in &request.ids {
            if let Some(path) =
                find_candidate_in_mailbox_dir(dir, std::slice::from_ref(id)).filter(valid)
            {
                return Some(path);
            }
        }
        self.index_match(dir, request, mode)
    }

    fn index_match(&self, dir: &Path, request: &Lookup<'_>, mode: LookupMode) -> Option<PathBuf> {
        if let Some(header) = request.header {
            if matches!(mode, LookupMode::Full)
                && let Some(path) = self.lookup_mailbox_header(dir, header)
                && request.accepts(dir, &path)
            {
                return Some(path);
            }
            // Only a confirmed headerless exact row can be used after the header search.
            let row = find_candidate_in_mailbox_dir(dir, &request.ids[..1])
                .or_else(|| self.registry.lookup_mailbox_by_stem(dir, &request.ids[0]))?;
            return (is_local_file_tree(dir, &row)
                && matches!(extract_message_id_header_uncached(&row), Ok(None)))
            .then_some(row);
        }
        if matches!(mode, LookupMode::Full)
            && !self.registry.contains_mailbox_index(&dir.to_path_buf())
        {
            self.registry
                .insert_mailbox_index(dir.to_owned(), build_mailbox_index(dir)?);
        }
        request.ids.iter().find_map(|id| {
            self.registry
                .lookup_mailbox_by_stem(dir, id)
                .filter(|path| request.accepts(dir, path))
        })
    }

    fn lookup_mailbox_header(
        &self,
        mailbox_dir: &Path,
        message_id_header: &str,
    ) -> Option<PathBuf> {
        if let Some(path) = self.lookup_mailbox_header_cached(mailbox_dir, message_id_header) {
            return Some(path);
        }

        let mailbox_path = mailbox_dir.to_path_buf();
        let mut index = {
            if self.registry.contains_mailbox_index(&mailbox_path) {
                self.registry.get_mailbox_index(&mailbox_path)?
            } else {
                let mut new_index = build_mailbox_index(mailbox_dir)?;
                ensure_mailbox_headers(&mut new_index);
                let matched = new_index.by_header.get(message_id_header).cloned();
                self.registry.insert_mailbox_index(mailbox_path, new_index);
                return matched;
            }
        };

        ensure_mailbox_headers(&mut index);
        if let Some(found) = index.by_header.get(message_id_header)
            && found.exists()
        {
            let result = found.clone();
            self.registry.insert_mailbox_index(mailbox_path, index);
            return Some(result);
        }
        self.registry.insert_mailbox_index(mailbox_path, index);
        None
    }

    fn lookup_mailbox_header_cached(
        &self,
        mailbox_dir: &Path,
        message_id_header: &str,
    ) -> Option<PathBuf> {
        self.registry
            .lookup_mailbox_by_header(mailbox_dir, message_id_header)
    }
}
#[derive(Clone, Copy, Debug)]
pub(crate) enum LookupMode {
    Quick,
    Full,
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
        let mut ids = vec![row.to_string()];
        for hint in hints {
            if !hint.is_empty() && hint.bytes().all(|b| b.is_ascii_digit()) && !ids.contains(hint) {
                ids.push(hint.to_owned());
            }
        }
        Self {
            key: CacheKey::new(root, row),
            url,
            ids,
            header: header.filter(|h| !h.is_empty() && !h.bytes().all(|b| b.is_ascii_digit())),
        }
    }

    fn accepts(&self, dir: &Path, path: &Path) -> bool {
        if !path.is_file() || !is_local_file_tree(dir, path) {
            return false;
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let Some(expected) = self.header else {
            return matches_candidate(name, &self.ids);
        };
        // A path may be reused after sync. Never validate against a cached header.
        match extract_message_id_header_uncached(path) {
            Ok(Some(found)) => found.trim_matches(['<', '>']) == expected.trim_matches(['<', '>']),
            Ok(None) | Err(_) => false,
        }
    }
}

fn is_local_file_tree(root: &Path, path: &Path) -> bool {
    // A speculative locator candidate may legitimately be missing.
    check_local_file_tree(root, path).unwrap_or(false)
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

fn candidate_mailbox_directories(base_path: &Path, mailbox_url: &str) -> Vec<PathBuf> {
    let Some(parsed) = MailboxUrl::parse(mailbox_url) else {
        return Vec::new();
    };

    let mut roots = vec![base_path.join(parsed.account_host())];
    if parsed.account_host().contains('@') && mailbox_url.starts_with("imap://") {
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
        file_name == emlx || file_name == partial
    })
}

fn find_candidate_in_mailbox_dir(mailbox_dir: &Path, candidate_ids: &[String]) -> Option<PathBuf> {
    for candidate_id in candidate_ids {
        let [emlx_name, partial_name] = file_name_candidates(candidate_id);

        for file_name in [&emlx_name, &partial_name] {
            let direct_messages = mailbox_dir.join("Messages").join(file_name);
            if direct_messages.exists() {
                return Some(direct_messages);
            }
        }

        for entry in fs::read_dir(mailbox_dir).ok()?.filter_map(Result::ok) {
            let child = entry.path();
            if !child.is_dir() {
                continue;
            }

            for file_name in [&emlx_name, &partial_name] {
                let child_messages = child.join("Messages").join(file_name);
                if child_messages.exists() {
                    return Some(child_messages);
                }
            }

            let data_root = child.join("Data");
            if !data_root.is_dir() {
                continue;
            }

            if let Some(path) = find_candidate_in_hashed_data_dir(&data_root, candidate_id) {
                return Some(path);
            }

            for level_one in fs::read_dir(&data_root).ok()?.filter_map(Result::ok) {
                let level_one_path = level_one.path();
                if !level_one_path.is_dir() {
                    continue;
                }

                for level_two in fs::read_dir(&level_one_path).ok()?.filter_map(Result::ok) {
                    let level_two_path = level_two.path();
                    if !level_two_path.is_dir() {
                        continue;
                    }

                    for file_name in [&emlx_name, &partial_name] {
                        let hashed_messages = level_two_path.join("Messages").join(file_name);
                        if hashed_messages.exists() {
                            return Some(hashed_messages);
                        }
                    }
                }
            }
        }
    }

    None
}

fn find_candidate_in_hashed_data_dir(data_root: &Path, candidate_id: &str) -> Option<PathBuf> {
    let bucket_segments = hashed_data_bucket_segments(candidate_id)?;
    let [emlx_name, partial_name] = file_name_candidates(candidate_id);

    for file_name in [&emlx_name, &partial_name] {
        let hashed_messages = bucket_segments
            .iter()
            .fold(data_root.to_path_buf(), |path, segment| path.join(segment));
        let hashed_messages = hashed_messages.join("Messages").join(file_name);
        if hashed_messages.exists() {
            return Some(hashed_messages);
        }
    }

    None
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

fn build_mailbox_index(mailbox_dir: &Path) -> Option<MailboxIndex> {
    if !mailbox_dir.exists() {
        return None;
    }
    let mut index = MailboxIndex::default();
    for entry in WalkDir::new(mailbox_dir)
        .max_depth(8)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(file_name) = entry.file_name().to_str() else {
            continue;
        };
        let path = Path::new(file_name);
        let is_emlx = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("emlx"));
        if !is_emlx {
            continue;
        }
        let path = entry.path().to_path_buf();
        let stem = file_name
            .trim_end_matches(".partial.emlx")
            .trim_end_matches(".emlx");
        index
            .by_stem
            .entry(stem.to_string())
            .or_insert(path.clone());
        index.header_candidates.push(path);
    }
    Some(index)
}

fn ensure_mailbox_headers(index: &mut MailboxIndex) {
    if index.headers_loaded {
        return;
    }
    for path in &index.header_candidates {
        if let Ok(Some(header)) = extract_message_id_header_uncached(path) {
            index
                .by_header
                .entry(header)
                .or_insert_with(|| path.clone());
        }
    }
    index.headers_loaded = true;
}

// A headerless message is usable by row ID only after reading the entire header block.
fn extract_message_id_header_uncached(path: &Path) -> std::io::Result<Option<String>> {
    let file = fs::File::open(path)?;
    let mut reader = BufReader::new(std::io::Read::take(file, 256 * 1024));
    let mut line = String::new();
    reader.read_line(&mut line)?;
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
            locator.lookup_mailbox_header(&mailbox_dir, "<lazy-cache@example.com>"),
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
                candidate_mailbox_directories(temp_dir.path(), url).is_empty(),
                "expected no candidates for invalid URL: {url}"
            );
        }
    }

    #[test]
    fn candidate_mailbox_directories_when_multiple_roots_exist_then_only_uses_account_host() {
        let temp_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp_dir.path().join("account-a")).unwrap();
        fs::create_dir_all(temp_dir.path().join("other-account")).unwrap();

        let candidates =
            candidate_mailbox_directories(temp_dir.path(), "imap://account-a/Sent%20Items");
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
        assert!(index.is_some());
        let index = index.unwrap();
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
}
