# Changelog

All notable changes to this project are documented in this file.

## [1.17.0] - 2026-12-31

### Security

- Open the Mail and Accounts databases read-only with SQLite locking. Reject linked database and journal files and discard reads when the index changes identity. Release MCP database connections between tool calls.
- Check account and mailbox provenance on every local message and preview lookup, including cached paths. Withhold conflicting or ambiguous external attachments.
- Treat malformed configuration, unknown YAML keys and explicit empty account selectors as startup errors. Canonical account IDs are case-sensitive.

### Fixed

- Read search previews and counts from the same SQLite snapshot as the page. Read requested recipients together with message metadata, including drafts.
- Refresh stale file matches after synchronization. Prefer complete downloads and skip saved attachments and nested mailboxes when locating a message.
- Match mailbox filters literally and restrict participant matches to To and CC. Reject blank filters, inverted date ranges and zero content limits.
- Return a JSON error for invalid CLI syntax and distinguish invalid attachment IDs, missing local files and retryable database locks.
- Accept explicit false values for `get-message --include-body` and `--include-attachments-summary`. Body-only requests skip external attachment lookup.

### Changed

- MCP clients should check `isError` for invalid tool arguments and missing requested resources. Malformed requests, unknown tools and server failures remain JSON-RPC errors. Stdio accepts up to eight concurrent tool calls and 64 starts per second.
- Preserve HTML-only body provenance and detect changed content on continuation. Report extraction limitations independently of delivery. PowerPoint text follows presentation order within a 32 MiB XML budget.
- Use the shared search implementation from CLI and MCP. Counted SQLite searches use a single read snapshot. Canonical filters work with incomplete account metadata.
- Replace chrono and serde_yaml with time and serde-saphyr. Refresh the Rust lockfile and CI actions.

[1.17.0]: https://github.com/like-a-freedom/rusty_apple_mail_mcp/compare/v1.16.0...v1.17.0

## [1.16.0] - 2026-12-06

### Security
- Eliminated cross-account existence and identifier oracles when `--scope-account` / `APPLE_MAIL_ACCOUNT` is active (#7):
  - `get_message` and `get_attachment_content` now return the exact same `MessageNotFound` error, `error_kind`, MCP error code, and CLI exit code (`3`) for out-of-scope and nonexistent message IDs before touching recipients, disk, or cache.
  - `search_messages` now filters account metadata to authorized accounts *before* resolving account selectors, so out-of-scope account filters never disclose canonical account IDs or cause cross-scope ambiguity.
  - Search predicates in the SQLite and fake repositories now apply `allowed_accounts` independently and fail closed on an empty allowlist.

### Fixed
- Fixed Unicode mailbox path decoding in `get_message` / `.emlx` lookup (#8, #9): mailbox URL segments are now percent-decoded once as valid UTF-8, preserving NFC/NFD accented folder names and literal `%` sequences, rejecting invalid UTF-8 / `/` / `\0`, and preventing panics on malformed escapes such as `%2é`.
- Fixed `extract_mailbox_name` converting literal `+` characters to spaces by unifying RFC 3986 percent-decoding and mailbox URL parsing into a shared `MailboxUrl` / `MailboxSegment` domain value object.

### Changed
- Tightened MCP `instructions`, tool descriptions, `mailbox` schema documentation, and CLI `--help` to follow progressive disclosure and stay aligned with current flags and schemas.

[1.16.0]: https://github.com/like-a-freedom/rusty_apple_mail_mcp/compare/v1.15.0...v1.16.0

## [1.15.0] - 2026-12-05

### Added
- Literal subject matching. `--subject-match literal` (CLI) and `subject_match: "literal"` (MCP) match the query as one exact substring, so brackets, `%`, `_` and `\` stay plain text. Literal mode needs a non-blank query and never falls back to token matching.
- Opt-in exact counts. `--include-total` (CLI) and `include_total: true` (MCP) add `total_matches`, the exact number of matching index rows for the same Scope and Filters before pagination. Ordinary responses omit the field and run no `COUNT`.

### Fixed
- A stable Page order for tied receive times: rows now sort by `date_received DESC, ROWID DESC`, so an unchanged index pages the same way on every run.
- `limit` outside 1–100, including `0`, is rejected as `bad_limit` instead of returning an ambiguous empty Page. A `next_offset` that would overflow `u32` is rejected at the Page boundary instead of failing on the next call.
- Empty continuation guidance names the offset and closes the traversal instead of asking the caller to broaden a search that was never attempted. Guidance no longer probes the index for an address, so an address reachable only outside the Scope cannot change the advice.

### Changed
- The count and the Page are read inside one short deferred transaction, so a concurrent commit cannot make them describe different snapshots.
- Modernized to the current stable toolchain (1.100): standard `assert_matches!`, inherent `str::from_utf8`, `array_windows`, `bool::toggle`, `if let` guards and `std::sync::LazyLock`; removed the unused `once_cell` and `csv` dependencies.
- `Cargo.lock` is now tracked so a tag, the CI binary and a local build share one dependency set.

[1.15.0]: https://github.com/like-a-freedom/rusty_apple_mail_mcp/compare/v1.14.0...v1.15.0

## [1.14.0] - 2026-11-12

### Added
- `skills` subcommand that serves the bundled agent skill, so an installed CLI can tell an agent how to use itself. `skills get apple-mail-cli` prints the guidance, `--ref <name>` loads one reference, and `--json` returns the same documents as an envelope.
- `--version` prints the package version, so an agent can check which version it is reading instructions for.

### Changed
- A validation failure shaped like a bad request now reports `error_kind: "usage_error"` instead of `"internal_error"`. Operational conditions keep a kind of their own: a missing body file reports `io_failure`, an excluded account reports `account_filter_invalid`, and a stale source revision or an out-of-range offset reports `usage_error` because the caller must correct the request.
- `--pretty` is accepted after the subcommand as well as before it.
- The help text and `--version` output use the installed binary name, `rusty_apple_mail_mcp`.

[1.14.0]: https://github.com/like-a-freedom/rusty_apple_mail_mcp/compare/v1.13.0...v1.14.0

## [1.13.0] - 2026-11-08

### Changed
- Updated all direct dependencies to their latest available releases.

### Fixed
- Validate MIME attachment name before searching for an external attachment file.

### Security
- Fail closed on unparseable mailbox URLs when an account allowlist is active, so out-of-scope mailboxes can no longer bypass the scope.
- Sanitize external attachment filenames to block path traversal (e.g. `../../secret.txt`) when looking up attachment files on disk.
- Cap `.emlx` file reads and external attachment reads at 256 MiB to prevent memory exhaustion from attacker-controlled messages.
- Cap decompressed ZIP entry size at 32 MiB for DOCX, XLSX, and PPTX extraction to mitigate decompression bombs.

[1.13.0]: https://github.com/like-a-freedom/rusty_apple_mail_mcp/compare/v1.12.0...v1.13.0

## [1.12.0] - 2026-10-14

### Changed
- Updated direct dependencies to their latest available releases and removed the fixed minimum Rust version.

### Fixed
- Preserve predefined and numeric XML character references in text extracted from XLSX, DOCX, and PPTX files.

[1.12.0]: https://github.com/like-a-freedom/rusty_apple_mail_mcp/compare/v1.11.0...v1.12.0
