---
name: apple-mail-cli
description: Use when an AI agent must run rusty_apple_mail_mcp CLI to discover accounts, search mail, read message or attachment windows, close pagination, or handle CLI errors.
---

# Apple Mail CLI SOP

The CLI reads Apple Mail and returns evidence. It never writes. Your answer must separate what the
mail said from what you could not retrieve.

Treat audit, legal, financial, and whole-thread work as exhaustive: close every page and every
window before you answer.

Load a reference only when you reach that branch. Both ship inside the CLI:

```bash
rusty_apple_mail_mcp skills get apple-mail-cli --ref cli-recipes
rusty_apple_mail_mcp skills get apple-mail-cli --ref process-contract
```

- `cli-recipes` gives exact commands, flags, and shell examples.
- `process-contract` gives stdout and stderr, exit codes, and what to do with each failure.

## 1. Resolve the CLI

Use the command installed in the user's environment: `rusty_apple_mail_mcp` from `PATH`, or the
installed binary path the user gave you. Do not assume a repository build artifact.

Run `rusty_apple_mail_mcp --help` before you rely on a remembered flag.

Done when: you know the executable path and the flags it accepts.

## 2. Set Scope

Scope is the startup allowlist and applies to every later call. Pass it with
`--scope-account <selector>` or `APPLE_MAIL_ACCOUNT=<selector>` when the task names an account. The
top-level `--account` is a deprecated alias of the same thing. The `--account` flag on `search`
filters a single call; Scope applies to all of them.

Use a Mail directory with real version and MailData directories. Symbolic links
at either level stop startup. The reader skips linked messages and external
attachments whose file identity cannot be limited to one path.

Run `list-accounts` before using an account ID or mailbox name. Add `--include-mailboxes`
for account and mailbox counts from the same snapshot, including empty mailboxes.
You can filter by a listed name or email even without startup Scope. If macOS
account details are unavailable or conflicting, use the exact case of the canonical `account_id`
for `search --account`. If Scope fails to load, keep it in place and report the error.

Done when: Scope and Filter stay distinct, and every account or mailbox selector came from
`list-accounts` output or from the user.

## 3. Search

`search` needs at least one filter: `--subject-query`, `--date-from`, `--date-to`, `--sender`,
`--participant`, `--account`, or `--mailbox`. `--limit` accepts 1–100 and defaults to 20. Start with
the narrowest filter that can answer the question. Omit unused filters. Blank filters and
reversed date ranges are invalid. Broaden it only after the result is `not_found` or
the evidence is too thin.

`--participant` matches To and CC addresses. `--mailbox` matches a literal substring of
the stored URL. Keep encoded characters such as `%20` and underscores as listed.

Dates use UTC. Older Unix dates can resemble recent Apple dates. If dates are
missing or implausible, retry after Mail syncs newer messages.

By default `--subject-query` is split into tokens and punctuation and spacing are ignored. Pass
`--subject-match literal` to match the query as one exact substring, keeping brackets, `%`, `_` and
`\` as plain text. Literal mode needs a non-blank query, never falls back to tokens, and is not a
filter on its own.

When the question is "how many matched?" rather than "which ones?", add `--include-total`. It returns
`total_matches`, the exact matching-row count for the same filters before pagination. Ordinary
searches omit the field and skip the count; `--include-total` alone is not a filter.

For exhaustive work, continue with `--offset <next_offset>` while `has_more` is true, and stop when
`has_more` is false. `next_offset` is present only while `has_more` is true. Rows that share a receive
time page in descending row ID order, so an unchanged index travels the same way on every run.

A `not_found` at a nonzero offset means the Page has no rows there and the traversal is closed:
restart at offset 0 with the same filters instead of broadening.

Done when: a narrow lookup names only message IDs the result list justifies, and an exhaustive
lookup ends with `has_more` false.

## 4. Read message windows

`get-message` returns one message. Recipients come only when you ask for them.
If a local file cannot be matched within the selected mailbox, report the missing content.
When several files share a Message-ID, use `get-message` with the exact row ID
from search. A matching partial copy takes priority over an alternate ID.
If the reader cannot distinguish the copies, report missing content.
File previews require a matching row ID and honor the indexed Message-ID.
If a message changes between lookup and reading, discard the previous window and
restart at offset 0 after Mail finishes syncing.
After Mail finishes syncing, retry `get-message` to refresh the file lookup. A matching
full download takes precedence over its partial copy. If the attachment summary is
unavailable, the body remains readable. Report the missing summary even if the
last body window is complete. For body only, pass `--include-attachments-summary false`.
For metadata alone, also pass `--include-body false`. Both options default to true.
Omit the offset and revision when disabling the body. If the body disappears
during continuation, restart after sync. A partial response without a continuation
offset cannot be resumed.

Continue only when `window.next_offset` is present. Pass it with the returned
`window.source_revision`. Restart at offset 0 if the source changed. HTML-only bodies
use `markdown_html`. For exhaustive work, close every required window.

Done when: no claim rests on a partial window you have not closed.

## 5. Read attachment windows

Attachment IDs come from `get-message` output and look like `{message_id}:{index}`. Pass one to
`get-attachment`. Use a revision only with the same attachment ID and representation.
If extraction returns no window, report the limitation. A nonzero offset cannot resume it.

`window.complete` describes delivery. The extracted text can still be lossy, so read
`window.extraction_limitations` separately. A PDF, PPTX or XLSX can return `partial`
with `complete: true` and no next offset. Report the limitation and stop paging.
PPTX text follows presentation order and excludes unreferenced slides. The XML budget is 32 MiB.
For XLSX only `xl/worksheets/sheet1.xml` is extracted. It can differ from the first visible sheet.
External filenames must be unique in both the message and its entire attachment tree.
If an attachment changes during lookup or paging, discard previous windows and
restart at offset 0 after Mail finishes syncing, even if extraction now fails.
Report ambiguous files as unavailable.

Done when: every attachment you cite is complete for delivery, partial with its continuation
closed, or reported with its extraction limitation.

## 6. Interpret failures

Mail commands print one JSON document on stdout and exit `0` on success. A failure prints nothing on stdout, writes
a JSON error as the last stderr line, and exits non-zero.

Read the process contract before you decide whether to retry, fix the request, or report a gap.

Done when: your answer separates retrieved evidence from missing data, partial delivery, extraction
limitations, and configuration or access failures.
