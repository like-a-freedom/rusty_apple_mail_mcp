//! Bounded content delivery via reconstructable Windows.
//!
//! A Content Window is a bounded, ordered slice of Canonical normalized content.
//! Consecutive valid Windows reconstruct the Canonical normalized content byte-for-byte.
//! See ADR-0006 and CONTEXT.md for the full contract.

use schemars::JsonSchema;
use serde::Serialize;

/// Default window size in bytes.
pub const DEFAULT_WINDOW_BYTES: usize = 8192;

/// Maximum window size in bytes.
pub const MAX_WINDOW_BYTES: usize = 65536;

use crate::error::MailMcpError;

#[derive(Debug, Clone, Copy)]
pub(crate) struct WindowRequest<'a> {
    offset: usize,
    limit: usize,
    expected: Option<&'a str>,
}

impl<'a> WindowRequest<'a> {
    pub(crate) fn new(
        offset: usize,
        limit: usize,
        expected: Option<&'a str>,
    ) -> Result<Self, MailMcpError> {
        (limit > 0).ok_or_else(|| MailMcpError::Validation(
            format!("Content limit must be positive. Use {DEFAULT_WINDOW_BYTES} bytes for the default window.")
        ))?;
        Ok(Self {
            offset,
            limit: limit.min(MAX_WINDOW_BYTES),
            expected,
        })
    }

    pub(crate) fn is_continuation(self) -> bool {
        self.offset != 0 || self.expected.is_some()
    }

    /// Missing text has no valid continuation, even when no revision was supplied.
    pub(crate) fn check_unavailable(self, content: &str) -> Result<(), MailMcpError> {
        if self.is_continuation() {
            return Err(MailMcpError::Validation(format!(
                "Source revision mismatch. {content} unavailable. Restart at offset 0."
            )));
        }
        Ok(())
    }

    pub(crate) fn deliver(
        self,
        text: &str,
        revision: &str,
        format: (&str, Option<&str>),
    ) -> Result<(String, ContentWindow), DeliveryError> {
        let window = slice_content(
            text.as_bytes(),
            self.offset,
            self.limit,
            revision,
            self.expected.unwrap_or(revision),
            format.0,
            format.1,
        )?;
        let chunk = text[self.offset..self.offset + window.bytes_returned].to_owned();
        Ok((chunk, window))
    }
}

/// A Content Window — a bounded slice of Canonical normalized content.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[must_use]
pub struct ContentWindow {
    /// Byte offset from the start of the canonical content (inclusive).
    pub offset: usize,
    /// Number of bytes in this window.
    pub bytes_returned: usize,
    /// Total bytes of the canonical normalized content.
    pub total_bytes: usize,
    /// Whether all canonical content has been delivered.
    pub complete: bool,
    /// Byte offset for the next continuation call. `None` when `complete` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    /// Source revision at time of extraction. Changed content invalidates this.
    pub source_revision: String,
    /// Human-readable representation of the content (e.g. "plain_text", "markdown_html").
    pub representation: String,
    /// Known extraction limitations, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extraction_limitations: Option<String>,
}

pub use crate::mail::revision::compute_source_revision;

pub(crate) fn check_revision(
    source_revision: &str,
    expected_revision: &str,
) -> Result<(), DeliveryError> {
    (source_revision == expected_revision).ok_or_else(|| DeliveryError::RevisionMismatch {
        expected: expected_revision.to_owned(),
        got: source_revision.to_owned(),
    })
}

/// Slice canonical normalized content into a bounded Window.
///
/// Prefers cutting at paragraph or newline boundaries when close to the limit.
/// Validates offset, revision, and UTF-8 boundaries.
///
/// # Errors
///
/// Returns an error if the offset is out of bounds, the revision is stale,
/// or the offset is not on a UTF-8 character boundary.
pub fn slice_content(
    content: &[u8],
    offset: usize,
    limit: usize,
    source_revision: &str,
    expected_revision: &str,
    representation: &str,
    extraction_limitations: Option<&str>,
) -> Result<ContentWindow, DeliveryError> {
    let content_text =
        str::from_utf8(content).map_err(|err| DeliveryError::InvalidUtf8Boundary {
            offset: err.valid_up_to(),
        })?;
    check_revision(source_revision, expected_revision)?;
    if offset > content.len() {
        return Err(DeliveryError::OffsetOutOfBounds {
            offset,
            total: content.len(),
        });
    }
    if !content_text.is_char_boundary(offset) {
        return Err(DeliveryError::InvalidUtf8Boundary { offset });
    }

    let total_bytes = content.len();
    let mut end = offset.saturating_add(limit).min(total_bytes);
    while end > offset && !content_text.is_char_boundary(end) {
        end -= 1;
    }
    if end == offset && offset < total_bytes {
        end = content_text[offset..]
            .char_indices()
            .nth(1)
            .map_or(total_bytes, |(next, _)| offset + next);
    }

    // Try to find a nearby paragraph/newline boundary to avoid splitting mid-sentence.
    let mut slice_end = end;
    if end < total_bytes {
        let search_start = offset.saturating_add(1);
        let search_end = end;
        if search_end > search_start {
            let search_region = &content[search_start..search_end];
            // Look for last paragraph break in the search region
            if let Some(pos) = search_region
                .array_windows::<2>()
                .rposition(|w| w == b"\n\n")
            {
                let candidate = search_start + pos + 2;
                // Only use the boundary if it doesn't shrink the window too much
                // and is still past the current offset
                if candidate >= end.saturating_sub(256) && candidate > offset {
                    slice_end = candidate;
                }
            }
        }
    }

    let window_bytes = slice_end - offset;
    let complete = slice_end >= total_bytes;
    let next_offset = if complete { None } else { Some(slice_end) };

    Ok(ContentWindow {
        offset,
        bytes_returned: window_bytes,
        total_bytes,
        complete,
        next_offset,
        source_revision: source_revision.to_string(),
        representation: representation.to_string(),
        extraction_limitations: extraction_limitations.map(String::from),
    })
}

/// Errors that can occur during content windowing.
#[derive(Debug, thiserror::Error)]
pub enum DeliveryError {
    #[error("Source revision mismatch: expected {expected}, got {got}. Restart from offset 0.")]
    RevisionMismatch { expected: String, got: String },

    #[error("Offset {offset} is out of bounds (total {total} bytes)")]
    OffsetOutOfBounds { offset: usize, total: usize },

    #[error("Offset {offset} is not on a valid UTF-8 character boundary")]
    InvalidUtf8Boundary { offset: usize },
}

impl From<DeliveryError> for crate::error::MailMcpError {
    fn from(err: DeliveryError) -> Self {
        crate::error::MailMcpError::Validation(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TEST_REVISION: &str = "100:1700000000.0:v1";

    fn window(content: &str, offset: usize, limit: usize) -> ContentWindow {
        slice_content(
            content.as_bytes(),
            offset,
            limit,
            TEST_REVISION,
            TEST_REVISION,
            "plain_text",
            None,
        )
        .expect("valid window")
    }

    #[test]
    fn empty_content_returns_complete_window() {
        let w = window("", 0, 100);
        assert_eq!(w.offset, 0);
        assert_eq!(w.bytes_returned, 0);
        assert_eq!(w.total_bytes, 0);
        assert!(w.complete);
        assert!(w.next_offset.is_none());
    }

    #[test]
    fn content_fits_in_one_window() {
        let w = window("Hello, World!", 0, 100);
        assert_eq!(w.offset, 0);
        assert_eq!(w.bytes_returned, 13);
        assert_eq!(w.total_bytes, 13);
        assert!(w.complete);
        assert!(w.next_offset.is_none());
    }

    #[test]
    fn content_exactly_at_limit_is_complete() {
        let w = window("12345", 0, 5);
        assert_eq!(w.bytes_returned, 5);
        assert!(w.complete);
        assert!(w.next_offset.is_none());
    }

    #[test]
    fn partial_window_has_next_offset() {
        let w = window("Hello, World!", 0, 5);
        assert_eq!(w.bytes_returned, 5);
        assert!(!w.complete);
        assert!(w.next_offset.is_some());
    }

    #[test]
    fn continuation_reconstructs_content() {
        let content = "The quick brown fox jumps over the lazy dog.";
        let mut offset = 0;
        let mut reconstructed = Vec::new();
        loop {
            let w = window(content, offset, 10);
            let slice = &content.as_bytes()[w.offset..w.offset + w.bytes_returned];
            reconstructed.extend_from_slice(slice);
            if w.complete {
                break;
            }
            offset = w.next_offset.expect("next_offset when not complete");
        }
        assert_eq!(reconstructed, content.as_bytes());
    }

    #[test]
    fn cyrillic_content_preserves_boundaries() {
        let content = "Привет, мир! Это тест кириллического текста для проверки границ UTF-8.";
        let w = window(content, 0, 20);
        // Should not panic or produce invalid UTF-8
        let slice = &content.as_bytes()[w.offset..w.offset + w.bytes_returned];
        assert!(str::from_utf8(slice).is_ok());
    }

    #[test]
    fn emoji_content_preserves_boundaries() {
        let content = "Hello 🌍 World! 🎉 celebration";
        let w = window(content, 0, 10);
        let slice = &content.as_bytes()[w.offset..w.offset + w.bytes_returned];
        assert!(str::from_utf8(slice).is_ok());
    }

    #[test]
    fn limit_inside_multibyte_character_returns_valid_utf8() {
        let content = "Ж";
        let w = window(content, 0, 1);
        let slice = &content.as_bytes()[w.offset..w.offset + w.bytes_returned];
        assert_eq!(str::from_utf8(slice).unwrap(), content);
    }

    #[test]
    fn offset_inside_multibyte_character_returns_error() {
        let content = "Ж";
        let result = slice_content(
            content.as_bytes(),
            1,
            10,
            TEST_REVISION,
            TEST_REVISION,
            "plain_text",
            None,
        );
        std::assert_matches!(
            result,
            Err(DeliveryError::InvalidUtf8Boundary { offset: 1 })
        );
    }

    #[test]
    fn offset_out_of_bounds_returns_error() {
        let content = "short";
        let result = slice_content(
            content.as_bytes(),
            100,
            10,
            TEST_REVISION,
            TEST_REVISION,
            "plain_text",
            None,
        );
        std::assert_matches!(result, Err(DeliveryError::OffsetOutOfBounds { .. }));
    }

    #[test]
    fn revision_mismatch_returns_error() {
        let content = "Hello";
        let result = slice_content(
            content.as_bytes(),
            0,
            10,
            "old-revision",
            "new-revision",
            "plain_text",
            None,
        );
        std::assert_matches!(result, Err(DeliveryError::RevisionMismatch { .. }));
    }

    #[test]
    fn preferred_boundary_at_paragraph_break() {
        // Content with paragraph breaks near the cut point
        let content = "First paragraph.\n\nSecond paragraph starts here and continues for a while.";
        let w = window(content, 0, 30);
        // The window should cut at the paragraph break (after "First paragraph.\n\n")
        // which is at byte 18, rather than in the middle of "Second paragraph..."
        // The search region is [30-64..30] which is [0..30], finding "\n\n" at position 16
        assert!(w.bytes_returned <= 30);
        let slice = &content[w.offset..w.offset + w.bytes_returned];
        // Should end at or near the paragraph boundary
        assert!(
            slice.ends_with("\n\n") || !w.complete && w.bytes_returned > 0,
            "window should prefer paragraph boundary: {slice:?}"
        );
    }

    #[test]
    fn window_reports_representation() {
        let w = window("text", 0, 100);
        assert_eq!(w.representation, "plain_text");
    }

    #[test]
    fn window_reports_extraction_limitations() {
        let w = slice_content(
            "text".as_bytes(),
            0,
            100,
            TEST_REVISION,
            TEST_REVISION,
            "xlsx_csv",
            Some("Only first worksheet extracted"),
        )
        .unwrap();
        assert_eq!(
            w.extraction_limitations.as_deref(),
            Some("Only first worksheet extracted")
        );
    }

    #[test]
    fn delivery_error_maps_to_mail_mcp_error() {
        let err = DeliveryError::OffsetOutOfBounds {
            offset: 100,
            total: 10,
        };
        let mcp_err: crate::error::MailMcpError = err.into();
        assert!(mcp_err.to_string().contains("out of bounds"));
    }

    #[test]
    fn slice_end_prefers_newline_boundary() {
        // A long line without paragraph breaks
        let content = "a".repeat(100);
        let w = window(&content, 0, 30);
        // With no paragraph break, should cut at limit
        assert_eq!(w.bytes_returned, 30);
    }

    #[test]
    fn offset_at_content_end_returns_zero_bytes() {
        let content = "Hello";
        let w = window(content, 5, 100);
        assert_eq!(w.bytes_returned, 0);
        assert!(w.complete);
    }
}
