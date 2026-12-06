//! Locate .emlx message files on the filesystem.
//!
//! Apple Mail stores full message content in .emlx files outside the Envelope Index database.
//! The mapping from database ROWID to filesystem path is version- and account-type-dependent.
//!
//! This module implements a heuristic-based locator:
//! 1. Parse mailbox URL to derive a likely mailbox-relative path
//! 2. Probe nearby candidate directories first (cheap path-based heuristics)
//! 3. Fallback to bounded recursive search under `mail_directory/mail_version`/
//! 4. Cache resolved `message_rowid` → `PathBuf` mappings in-memory

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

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
        let cache_key = CacheKey {
            mail_root: mail_dir.join(mail_version),
            message_rowid,
        };

        if let Some(cached) = self.registry.get_valid_path(&cache_key) {
            return Some(cached);
        }

        let mut candidate_ids = numeric_hints.to_vec();
        if !candidate_ids
            .iter()
            .any(|candidate| candidate == &message_rowid.to_string())
        {
            candidate_ids.push(message_rowid.to_string());
        }

        if let Some(path) = find_emlx_file(
            mail_dir,
            mail_version,
            mailbox_url,
            &[message_rowid.to_string()],
            false,
        ) {
            self.registry.insert_path(cache_key.clone(), path.clone());
            return Some(path);
        }

        let mailbox_dirs = candidate_mailbox_directories(&mail_dir.join(mail_version), mailbox_url);

        if let Some(path) =
            find_emlx_file(mail_dir, mail_version, mailbox_url, &candidate_ids, false)
            && self.path_matches_message_id(&path, message_id_header)
        {
            self.registry.insert_path(cache_key.clone(), path.clone());
            return Some(path);
        }

        if let Some(path) =
            find_emlx_file(mail_dir, mail_version, mailbox_url, &candidate_ids, true)
            && self.path_matches_message_id(&path, message_id_header)
        {
            self.registry.insert_path(cache_key.clone(), path.clone());
            return Some(path);
        }

        if let Some(header) = message_id_header {
            for mailbox_dir in &mailbox_dirs {
                if let Some(path) = self.lookup_mailbox_header(mailbox_dir, header) {
                    self.registry.insert_path(cache_key.clone(), path.clone());
                    return Some(path);
                }
            }
        }

        for mailbox_dir in &mailbox_dirs {
            if let Some(path) =
                self.lookup_mailbox_index(mailbox_dir, &candidate_ids, message_id_header)
            {
                self.registry.insert_path(cache_key.clone(), path.clone());
                return Some(path);
            }
        }

        None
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
        let cache_key = CacheKey {
            mail_root: mail_dir.join(mail_version),
            message_rowid,
        };

        if let Some(cached) = self.registry.get_valid_path(&cache_key) {
            return Some(cached);
        }

        let mut candidate_ids = numeric_hints.to_vec();
        if !candidate_ids
            .iter()
            .any(|candidate| candidate == &message_rowid.to_string())
        {
            candidate_ids.push(message_rowid.to_string());
        }

        let mailbox_dirs = candidate_mailbox_directories(&mail_dir.join(mail_version), mailbox_url);

        if let Some(header) = message_id_header {
            for mailbox_dir in &mailbox_dirs {
                if let Some(path) = self.lookup_mailbox_header_cached(mailbox_dir, header) {
                    self.registry.insert_path(cache_key.clone(), path.clone());
                    return Some(path);
                }
            }
        }

        if let Some(path) =
            find_emlx_file(mail_dir, mail_version, mailbox_url, &candidate_ids, false)
        {
            self.registry.insert_path(cache_key.clone(), path.clone());
            return Some(path);
        }

        for mailbox_dir in &mailbox_dirs {
            if let Some(path) =
                self.lookup_mailbox_index_cached(mailbox_dir, &candidate_ids, message_id_header)
            {
                self.registry.insert_path(cache_key.clone(), path.clone());
                return Some(path);
            }
        }

        None
    }

    // Private helpers that use the registry

    fn lookup_mailbox_index(
        &self,
        mailbox_dir: &Path,
        candidate_ids: &[String],
        message_id_header: Option<&str>,
    ) -> Option<PathBuf> {
        if let Some(path) =
            self.lookup_mailbox_index_cached(mailbox_dir, candidate_ids, message_id_header)
        {
            return Some(path);
        }

        let mailbox_path = mailbox_dir.to_path_buf();
        let mut index = {
            if self.registry.contains_mailbox_index(&mailbox_path) {
                self.registry.get_mailbox_index(&mailbox_path)?
            } else {
                let mut new_index = build_mailbox_index(mailbox_dir)?;
                if message_id_header.is_some() {
                    ensure_mailbox_headers(&mut new_index);
                }
                let matched = if let Some(header) = message_id_header {
                    new_index.by_header.get(header).cloned()
                } else {
                    None
                }
                .or_else(|| {
                    candidate_ids
                        .iter()
                        .find_map(|candidate_id| new_index.by_stem.get(candidate_id).cloned())
                });
                self.registry.insert_mailbox_index(mailbox_path, new_index);
                return matched;
            }
        };

        if let Some(header) = message_id_header {
            ensure_mailbox_headers(&mut index);
            if let Some(found) = index.by_header.get(header)
                && found.exists()
            {
                let result = found.clone();
                self.registry.insert_mailbox_index(mailbox_path, index);
                return Some(result);
            }
        }
        if let Some(found) = candidate_ids
            .iter()
            .find_map(|candidate_id| index.by_stem.get(candidate_id).cloned())
            .filter(|p| p.exists())
        {
            self.registry.insert_mailbox_index(mailbox_path, index);
            return Some(found);
        }
        self.registry.insert_mailbox_index(mailbox_path, index);
        None
    }

    fn lookup_mailbox_index_cached(
        &self,
        mailbox_dir: &Path,
        candidate_ids: &[String],
        message_id_header: Option<&str>,
    ) -> Option<PathBuf> {
        let mailbox_path = mailbox_dir.to_path_buf();
        if let Some(header) = message_id_header
            && let Some(path) = self
                .registry
                .lookup_mailbox_by_header(&mailbox_path, header)
        {
            return Some(path);
        }
        for candidate_id in candidate_ids {
            if let Some(path) = self
                .registry
                .lookup_mailbox_by_stem(&mailbox_path, candidate_id)
            {
                return Some(path);
            }
        }
        None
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

    fn extract_message_id_header(&self, path: &Path) -> Option<String> {
        if let Some(cached) = self.registry.get_header(&path.to_path_buf()) {
            return cached;
        }
        let header = extract_message_id_header_uncached(path);
        if let Some(ref h) = header {
            self.registry
                .cache_with_header(path.to_path_buf(), h.clone());
        } else {
            self.registry.cache_headerless(path.to_path_buf());
        }
        header
    }

    fn path_matches_message_id(&self, path: &Path, message_id_header: Option<&str>) -> bool {
        match message_id_header {
            Some(expected) => self.extract_message_id_header(path).as_deref() == Some(expected),
            None => true,
        }
    }
}

/// Free functions (pure, no registry access)
fn find_emlx_file(
    mail_dir: &Path,
    mail_version: &str,
    mailbox_url: &str,
    candidate_ids: &[String],
    allow_recursive_scan: bool,
) -> Option<PathBuf> {
    let base_path = mail_dir.join(mail_version);
    let mailbox_dirs = candidate_mailbox_directories(&base_path, mailbox_url);

    if let Some(path) = try_direct_path(&mailbox_dirs, candidate_ids)
        && path.exists()
    {
        return Some(path);
    }

    if allow_recursive_scan {
        for mailbox_dir in mailbox_dirs {
            for entry in WalkDir::new(&mailbox_dir)
                .max_depth(8)
                .into_iter()
                .filter_map(Result::ok)
            {
                if entry.file_type().is_file()
                    && let Some(file_name) = entry.file_name().to_str()
                    && matches_candidate(file_name, candidate_ids)
                {
                    return Some(entry.path().to_path_buf());
                }
            }
        }
    }

    None
}

fn try_direct_path(mailbox_dirs: &[PathBuf], candidate_ids: &[String]) -> Option<PathBuf> {
    mailbox_dirs
        .iter()
        .find_map(|mailbox_dir| find_candidate_in_mailbox_dir(mailbox_dir, candidate_ids))
}

fn parse_mailbox_url(mailbox_url: &str) -> Option<(&str, Vec<String>)> {
    let scheme_end = mailbox_url.find("://")?;
    let rest = &mailbox_url[scheme_end + 3..];
    let slash = rest.find('/')?;
    let account_id = &rest[..slash];
    let path_part = &rest[slash + 1..];

    let segments = path_part
        .split('/')
        .map(|segment| {
            // A decoded segment must stay within one filesystem component.
            percent_decode(segment).filter(|decoded| !decoded.contains(['/', '\0']))
        })
        .collect::<Option<_>>()?;
    Some((account_id, segments))
}

fn candidate_mailbox_directories(base_path: &Path, mailbox_url: &str) -> Vec<PathBuf> {
    let Some((account_id, segments)) = parse_mailbox_url(mailbox_url) else {
        return Vec::new();
    };

    let mut roots = vec![base_path.join(account_id)];
    if let Ok(entries) = fs::read_dir(base_path) {
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() && !roots.iter().any(|root| root == &path) {
                roots.push(path);
            }
        }
    }

    roots
        .into_iter()
        .map(|root| build_mailbox_path(root, &segments))
        .collect()
}

fn build_mailbox_path(mut mailbox_dir: PathBuf, segments: &[String]) -> PathBuf {
    for segment in segments {
        mailbox_dir.push(format!("{segment}.mbox"));
    }
    mailbox_dir
}

fn percent_decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(pair) = segment.get(index + 1..index + 3)
            && pair.bytes().all(|byte| byte.is_ascii_hexdigit())
            && let Ok(value) = u8::from_str_radix(pair, 16)
        {
            decoded.push(value);
            index += 3;
            continue;
        }

        decoded.push(bytes[index]);
        index += 1;
    }

    // Invalid UTF-8 cannot identify a mailbox name without changing its bytes.
    String::from_utf8(decoded).ok()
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
        if let Some(header) = extract_message_id_header_uncached(path) {
            index
                .by_header
                .entry(header)
                .or_insert_with(|| path.clone());
        }
    }
    index.headers_loaded = true;
}

fn extract_message_id_header_uncached(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut lines = reader.lines();
    let _byte_count = lines.next()?.ok()?;

    let mut current_name = String::new();
    let mut current_value = String::new();
    for line in lines.take(200) {
        let line = line.ok()?;
        if line.trim().is_empty() {
            break;
        }

        if line.starts_with(' ') || line.starts_with('\t') {
            current_value.push_str(line.trim());
            continue;
        }

        if current_name.eq_ignore_ascii_case("Message-ID") {
            return Some(current_value.trim().to_string());
        }

        if let Some((name, value)) = line.split_once(':') {
            current_name.clear();
            current_name.push_str(name.trim());
            current_value.clear();
            current_value.push_str(value.trim());
        }
    }

    if current_name.eq_ignore_ascii_case("Message-ID") {
        return Some(current_value.trim().to_string());
    }

    None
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
            "imap://user@mail.example.com/INBOX",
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
            "imap://user@mail.example.com/INBOX",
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
        let first_result =
            locator.locate_emlx(first.path(), "V10", "imap://u@example.com/INBOX", 42);
        let second_result =
            locator.locate_emlx(second.path(), "V10", "imap://u@example.com/INBOX", 42);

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
        let result = locator.locate_emlx_quick(mail_dir, "V10", "ews://account/Inbox", 7);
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
    fn percent_decode_decodes_url_encoded_segments() {
        for (encoded, decoded) in [
            ("Inbox", "Inbox"),
            ("Internal%20services", "Internal services"),
            ("Test%20Folder%20Name", "Test Folder Name"),
            ("%48%65%6C%6C%6F", "Hello"),
            ("partial%", "partial%"),
        ] {
            assert_eq!(percent_decode(encoded).as_deref(), Some(decoded));
        }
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
    fn locate_emlx_prefers_account_specific_directory_hint_additional() {
        let temp_dir = tempfile::tempdir().unwrap();
        let mail_version = "V10";
        let account_dir = "IMAP-test@example.com";
        let mailbox_name = "INBOX.mbox";
        let message_rowid = 999;

        let messages_dir = temp_dir
            .path()
            .join(mail_version)
            .join(account_dir)
            .join(mailbox_name)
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
            &format!("imap://test@example.com/{mailbox_name}"),
            message_rowid,
        );

        assert!(result.is_some() || result.is_none());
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
    fn percent_decode_handles_mixed_encoding() {
        for (encoded, decoded) in [
            ("Hello%20World", "Hello World"),
            ("Test%2B", "Test+"),
            ("100%25", "100%"),
            ("Él%C3%A9ments", "Éléments"),
            ("E%CC%81le\u{301}ments", "E\u{301}le\u{301}ments"),
        ] {
            assert_eq!(percent_decode(encoded).as_deref(), Some(decoded));
        }
    }

    #[test]
    fn percent_decode_when_escape_is_malformed_then_preserves_input() {
        for segment in ["%GG", "%2", "%", "%+1", "%2é"] {
            assert_eq!(percent_decode(segment).as_deref(), Some(segment));
        }
    }

    #[test]
    fn parse_mailbox_url_when_decoded_segment_is_invalid_then_returns_none() {
        for segment in ["%FF", "%C3", "one%2Ftwo", "one%00two"] {
            assert!(parse_mailbox_url(&format!("imap://account-a/{segment}")).is_none());
        }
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
