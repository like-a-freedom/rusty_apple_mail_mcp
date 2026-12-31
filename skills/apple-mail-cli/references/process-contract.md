# Process contract

Read this when a command fails, returns partial data, or you need to know how stdout, stderr, and
exit codes fit together.

## Streams

A successful mail command writes one JSON document to stdout and exits `0`. A failed command writes
nothing to stdout, writes diagnostics to stderr, and writes a structured JSON error as the final
stderr line. Syntax errors also return JSON with `usage_error` and exit 2. Help and version
requests still print plain text.

Done when: you parse stdout only for a successful command, and the last stderr line for a failed
one.

## Exit codes and error kinds

Branch on `error_kind`. The exit code is the coarse category.

| `error_kind` | Exit | Agent action |
|---|---:|---|
| `missing_filter`, `bad_limit`, `bad_date`, `bad_message_id`, `bad_attachment_id`, `account_filter_invalid`, `usage_error` | `2` | Fix the request and call again |
| `message_not_found`, `attachment_not_found` | `3` | Give up, or ask the user for a valid ID |
| `database_locked` | `4` | Retry after a short delay |
| `database_not_found`, `config_error` | `5` | Fix the configuration, including Full Disk Access |
| `io_failure` | `1` or `5` | Retry once, then check the file and its permissions |
| `internal_error` | `1` | Report a bug |

Done when: you branch on the category instead of treating every non-zero exit as the same failure.

## Error handling

A structured error carries `error_kind`, `message`, and `guidance`.

- Fix bad parameters directly when the kind says the arguments are wrong. `bad_limit` covers a
  search limit outside 1–100 or a zero content limit. Message and attachment windows
  default to 8192 bytes and cap the target at 65536. A small window can expand to fit
  one complete UTF-8 character.
- `--subject-match literal` alone returns `missing_filter`. With another filter, omitting
  `--subject-query` returns `usage_error`. An empty or whitespace-only subject also returns
  `usage_error` in literal mode.
- `total_matches` appears only when you passed `--include-total`. It counts matching index rows, not
  returned messages or bodies, so a Page can hold fewer rows than the count.
- Broaden the query only after `outcome: "not_found"` on a first Page (offset 0) proves the current
  evidence path failed. A `not_found` at a nonzero offset closes the traversal: restart at offset 0
  with the same filters instead.
- A malformed, unreadable or unknown-key `config.yaml` stops mail commands with `config_error`
  and exit 5. Check the file beside the executable first, then the home configuration.
  Set a nonempty `apple_mail_account` when scoping. Null and blank values are rejected.
- Set `--mail-version` to a single directory name such as `V10`. Put the parent path in `--mail-directory`.
- For `io_failure` while reading an attachment, check access to the file and sibling directories, then check local Mail sync.
- Retry `database_locked` after a short delay. If Mail replaces the index during a read,
  discard the result and retry after synchronization. Restart a running MCP server.
- Use the original local database and journal files. The reader rejects symbolic links
  and hard links to these files. Never rename, delete, repair or checkpoint Mail's files.
  If SQLite reports a recovery error, let Mail reopen its database before retrying.
- Account IDs in Scope and account Filters are literal. Use the spelling from discovery.
- Ask for access or configuration when Full Disk Access, the mail path, the mail version, the account selector, or the Scope is missing.

Done when: your answer separates retrieved evidence from missing data, partial delivery, extraction
limitations, and configuration or access failures.
