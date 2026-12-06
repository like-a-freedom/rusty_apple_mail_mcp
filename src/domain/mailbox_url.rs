//! Domain value objects for Apple Mail mailbox URLs and RFC 3986 percent-decoding.

/// A single decoded, filesystem-safe mailbox path segment.
///
/// Guarantees by construction that the segment:
/// - has been percent-decoded as valid UTF-8 exactly once,
/// - is non-empty, and
/// - contains neither `'/'` nor `'\0'`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MailboxSegment(String);

impl MailboxSegment {
    /// Parse a single raw URL path segment into a safe [`MailboxSegment`].
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let decoded = percent_decode_utf8(raw)?;
        if decoded.is_empty() || decoded.contains(['/', '\0']) {
            return None;
        }
        Some(Self(decoded))
    }

    /// Borrow the decoded segment name.
    #[cfg(test)]
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// Format this segment as its on-disk Apple Mail `.mbox` directory name.
    pub(crate) fn mbox_dir_name(&self) -> String {
        format!("{}.mbox", self.0)
    }
}

/// Parsed Apple Mail mailbox URL (`<scheme>://<account_host>/<seg1>/<seg2>...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MailboxUrl {
    account_host: String,
    segments: Vec<MailboxSegment>,
}

impl MailboxUrl {
    /// Extract `(scheme, account_host)` from a mailbox URL prefix (`scheme://host/...`).
    ///
    /// Requires a non-empty scheme, a non-empty host, and a `'/'` separating the
    /// host from the mailbox path. Does not validate path segments, so account
    /// aggregation remains resilient to malformed mailbox paths.
    pub(crate) fn parse_account_prefix(raw: &str) -> Option<(&str, &str)> {
        let scheme_end = raw.find("://")?;
        let scheme = &raw[..scheme_end];
        if scheme.is_empty() {
            return None;
        }
        let rest = &raw[scheme_end + 3..];
        let slash = rest.find('/')?;
        let account_host = &rest[..slash];
        if account_host.is_empty() {
            return None;
        }
        Some((scheme, account_host))
    }

    /// Parse and validate a full mailbox URL for local filesystem lookup.
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let (scheme, account_host) = Self::parse_account_prefix(raw)?;
        if account_host == "." || account_host == ".." || account_host.contains(['/', '\\', '\0']) {
            return None;
        }

        let path_start = scheme.len() + 3 + account_host.len() + 1;
        let path_part = &raw[path_start..];
        let segments = path_part
            .split('/')
            .map(MailboxSegment::parse)
            .collect::<Option<Vec<_>>>()?;

        Some(Self {
            account_host: account_host.to_string(),
            segments,
        })
    }

    /// Account directory identifier extracted from the URL authority.
    pub(crate) fn account_host(&self) -> &str {
        &self.account_host
    }

    /// Decoded, filesystem-safe mailbox path segments.
    pub(crate) fn segments(&self) -> &[MailboxSegment] {
        &self.segments
    }
}

/// Percent-decode a URL path segment strictly as UTF-8.
///
/// Malformed percent escapes (such as `%GG`, `%2`, `%`, `%+1`, `%2é`) are
/// preserved literally. Returns `None` if the decoded byte sequence is not
/// valid UTF-8.
pub(crate) fn percent_decode_utf8(segment: &str) -> Option<String> {
    String::from_utf8(percent_decode_bytes(segment)).ok()
}

/// Percent-decode a URL path segment lossily for human-facing display.
///
/// Preserves literal `'+'` characters (RFC 3986 path semantics, not form
/// encoding) and replaces invalid UTF-8 byte sequences with `U+FFFD`.
pub(crate) fn percent_decode_lossy(segment: &str) -> String {
    String::from_utf8_lossy_owned(percent_decode_bytes(segment))
}

fn percent_decode_bytes(segment: &str) -> Vec<u8> {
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

    decoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_utf8_decodes_valid_sequences_and_preserves_plus() {
        for (encoded, expected) in [
            ("", ""),
            ("Inbox", "Inbox"),
            ("Sent%20Items", "Sent Items"),
            ("%48%65%6C%6C%6F", "Hello"),
            ("Drafts+Folder", "Drafts+Folder"),
            ("Test%2B", "Test+"),
            ("100%25", "100%"),
            ("foo%%20bar", "foo% bar"),
            ("Él%C3%A9ments", "Éléments"),
            ("%c3%a9l%c3%a9ments", "éléments"),
            ("E%CC%81le\u{301}ments", "E\u{301}le\u{301}ments"),
        ] {
            assert_eq!(percent_decode_utf8(encoded).as_deref(), Some(expected));
        }
    }

    #[test]
    fn percent_decode_utf8_when_escape_is_malformed_then_preserves_input() {
        for segment in ["%GG", "%2", "%", "partial%", "%+1", "%2é", "foo%2gbar"] {
            assert_eq!(percent_decode_utf8(segment).as_deref(), Some(segment));
        }
    }

    #[test]
    fn percent_decode_utf8_when_bytes_are_invalid_utf8_then_returns_none() {
        for segment in ["%FF", "%C3", "%E0%80"] {
            assert!(percent_decode_utf8(segment).is_none());
        }
    }

    #[test]
    fn percent_decode_lossy_preserves_plus_and_replaces_invalid_utf8() {
        assert_eq!(percent_decode_lossy("Drafts+Folder"), "Drafts+Folder");
        assert_eq!(percent_decode_lossy("foo%%20bar"), "foo% bar");
        assert_eq!(percent_decode_lossy("%FF"), "\u{FFFD}");
    }

    #[test]
    fn mailbox_url_parse_when_valid_unicode_nested_then_decodes_once() {
        let parsed = MailboxUrl::parse("imap://account-a/%C3%89quipe/Notes%2520finales")
            .expect("valid mailbox URL");
        assert_eq!(parsed.account_host(), "account-a");
        let names: Vec<&str> = parsed
            .segments()
            .iter()
            .map(MailboxSegment::as_str)
            .collect();
        assert_eq!(names, vec!["Équipe", "Notes%20finales"]);
        assert_eq!(parsed.segments()[1].mbox_dir_name(), "Notes%20finales.mbox");
    }

    #[test]
    fn mailbox_url_parse_when_malformed_or_unsafe_then_returns_none() {
        for url in [
            "",
            "just-a-string",
            "://account-a/INBOX",
            "imap://account-a",
            "imap:///INBOX",
            "imap://../INBOX",
            "imap://./INBOX",
            "imap://account-a/",
            "imap://account-a/INBOX/",
            "imap://account-a/A//B",
            "imap://account-a/%FF",
            "imap://account-a/%C3",
            "imap://account-a/one%2Ftwo",
            "imap://account-a/one%00two",
        ] {
            assert!(
                MailboxUrl::parse(url).is_none(),
                "expected None for invalid URL: {url}"
            );
        }
    }

    #[test]
    fn parse_account_prefix_handles_valid_and_invalid_urls() {
        assert_eq!(
            MailboxUrl::parse_account_prefix("ews://work.example.com/INBOX"),
            Some(("ews", "work.example.com"))
        );
        assert_eq!(
            MailboxUrl::parse_account_prefix("imap://acc/%FF"),
            Some(("imap", "acc"))
        );
        for url in [
            "",
            "no-scheme",
            "://host/INBOX",
            "ews://nopath",
            "imap:///INBOX",
        ] {
            assert_eq!(MailboxUrl::parse_account_prefix(url), None);
        }
    }
}
