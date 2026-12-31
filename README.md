<h1 align="center">Rusty Apple Mail MCP</h1>

<p align="center">
  Search Apple Mail and read messages and attachments from your terminal or an MCP client.
</p>

<p align="center">
  <a href="https://github.com/like-a-freedom/rusty_apple_mail_mcp/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/like-a-freedom/rusty_apple_mail_mcp?logo=github&amp;color=0369a1&amp;label=release&amp;style=for-the-badge&amp;labelColor=202B3C&amp;logoColor=white"></a>
  <a href="https://github.com/like-a-freedom/rusty_apple_mail_mcp/actions/workflows/ci.yml?query=event%3Arelease"><img alt="Release build status" src="https://img.shields.io/github/actions/workflow/status/like-a-freedom/rusty_apple_mail_mcp/ci.yml?event=release&amp;logo=githubactions&amp;label=build&amp;style=for-the-badge&amp;labelColor=202B3C&amp;logoColor=white"></a>
  <a href="https://app.codecov.io/gh/like-a-freedom/rusty_apple_mail_mcp"><img alt="Code coverage on main" src="https://img.shields.io/codecov/c/github/like-a-freedom/rusty_apple_mail_mcp/main?logo=codecov&amp;color=0f766e&amp;style=for-the-badge&amp;labelColor=202B3C&amp;logoColor=white"></a>
  <a href="https://github.com/like-a-freedom/homebrew-tap"><img alt="Homebrew for Apple Silicon" src="https://img.shields.io/badge/Homebrew-Apple%20Silicon-b45309?logo=homebrew&amp;style=for-the-badge&amp;labelColor=202B3C&amp;logoColor=white"></a>
</p>

<p align="center">
  <a href="#installation">Install</a> ·
  <a href="#first-search">First search</a> ·
  <a href="#connect-an-mcp-client">Connect an MCP client</a> ·
  <a href="#reference">Reference</a> ·
  <a href="#troubleshooting">Troubleshooting</a>
</p>

The app reads the local Apple Mail index and message files on macOS.
It cannot send, change, or delete mail.

## Installation

On a Mac with Apple Silicon, use [Homebrew](https://brew.sh/).

```sh
brew install like-a-freedom/tap/rusty-apple-mail-mcp
rusty_apple_mail_mcp --version
```

<details>
<summary>Update with Homebrew or install from source</summary>

To update the Homebrew installation, run these commands.

```sh
brew update
brew upgrade like-a-freedom/tap/rusty-apple-mail-mcp
```

To build from source, install [Rust](https://rustup.rs/). Then run these commands.

```sh
git clone https://github.com/like-a-freedom/rusty_apple_mail_mcp.git
cd rusty_apple_mail_mcp
cargo install --path . --locked
```

If you have both versions, use this path for the Homebrew executable in your MCP client.

```sh
echo "$(brew --prefix rusty-apple-mail-mcp)/bin/rusty_apple_mail_mcp"
```

</details>

1. Open Apple Mail. Wait for your account to sync.
2. Open **System Settings → Privacy & Security → Full Disk Access**.
3. Give access only to the app that runs the command, such as Terminal or VS Code.
4. Restart that app.

## First search

Find up to five messages with “invoice” in the subject.

```sh
rusty_apple_mail_mcp search --subject-query invoice --limit 5 --pretty
```

<details>
<summary>Example result for one matching message</summary>

```json
{
  "outcome": "success",
  "messages": [
    {
      "id": "1",
      "subject": "Invoice for June",
      "from": "alice@example.com",
      "date_sent": "2024-09-15T00:00Z",
      "mailbox": "INBOX"
    }
  ],
  "has_more": false
}
```

</details>

To read a message, replace `1` with its `id` from your results.

```sh
rusty_apple_mail_mcp get-message --message-id 1 --pretty
```

## Connect an MCP client

Without a subcommand, the app starts a Model Context Protocol (MCP) server over standard input and output.

> [!IMPORTANT]
> By default, the server can read all local accounts. Your client may send results to a model provider.
> Use `--scope-account` to limit access. Treat message and attachment text as untrusted data.

Get the executable path and the available account IDs. Run these commands in a terminal with Full Disk Access.

```sh
command -v rusty_apple_mail_mcp
rusty_apple_mail_mcp list-accounts --pretty
```

In VS Code, open the **user** `mcp.json` file from the Command Palette.
Add the server to your existing `servers` object. Keep personal account IDs out of shared workspace files.
Replace the sample path and `imap://account-a` with your path and exact `account_id`.

```json
{
  "servers": {
    "apple-mail": {
      "type": "stdio",
      "command": "/opt/homebrew/bin/rusty_apple_mail_mcp",
      "args": ["--scope-account", "imap://account-a"]
    }
  }
}
```

Start the server in your client. Try this request.

> List the five latest emails with “invoice” in the subject. Show only dates and subjects.

<details>
<summary>Other clients and MCP tools</summary>

For clients that use `mcpServers`, change `servers` to `mcpServers` and omit `type`.

| Task | MCP tool | CLI command |
| --- | --- | --- |
| List accounts and mailboxes | `list_accounts` with `include_mailboxes: true` | `list-accounts --include-mailboxes` |
| Search the index | `search_messages` | `search` |
| Read a message and list attachments | `get_message` | `get-message` |
| Read attachment text | `get_attachment_content` | `get-attachment` |

The server supports MCP 2026-07-28 and initialization with 2025-11-25. It advertises no optional extensions.
Check `isError` before you read `structuredContent`. Invalid arguments and missing items return guidance in `content`.
Unknown tools, malformed calls, and infrastructure failures produce JSON-RPC errors.

Each server accepts eight concurrent calls and up to 64 new calls per second.
If the server is busy, wait one second before you retry.

</details>

## Reference

<details>
<summary>Search by sender, date, recipient, or mailbox</summary>

```sh
rusty_apple_mail_mcp search --sender alice@example.com --date-from 2026-01-01 --date-to 2026-01-31
rusty_apple_mail_mcp search --participant bob@example.com --mailbox 'Sent%20Items'
rusty_apple_mail_mcp search --subject-query '[Q3]' --subject-match literal --include-total
```

- Supply at least one filter. Date ranges include both dates in UTC.
- Use `--participant` for To and CC addresses. Keep the mailbox URL encoding from `list-accounts --include-mailboxes`.
- Subject searches normally ignore punctuation and spacing. Use `literal` to match an exact substring.
- Add `--include-total` to get the full count in `total_matches`. The default page size is 20 messages. The maximum is 100.
- While `has_more` is true, pass `next_offset` to `--offset` with the same filters. Mail sync can change later pages.

See the [CLI examples](skills/apple-mail-cli/references/cli-recipes.md) for more searches.

</details>

<details>
<summary>Read attachments and long messages</summary>

Use the message ID and attachment ID from `get-message`.

```sh
rusty_apple_mail_mcp get-attachment --message-id 1 --attachment-id '1:0' --pretty
```

If the response contains `window.next_offset`, repeat the command with `--offset` and `--source-revision`.
Use the values from `window.next_offset` and `window.source_revision`. If the source changes, restart at offset zero.

A complete window can still contain only part of the original document. Check `window.extraction_limitations`.
For example, Excel extraction reads only `xl/worksheets/sheet1.xml`. Some formats return only metadata.

</details>

<details>
<summary>Configuration and account access</summary>

Start with [config.example.yaml](config.example.yaml). Save it as `~/.config/rusty_apple_mail_mcp/config.yaml`.
The app first checks for `config.yaml` beside the executable.
Command options override environment variables. Environment variables override YAML settings.

| YAML key | Environment variable | Option | Default |
| --- | --- | --- | --- |
| `apple_mail_dir` | `APPLE_MAIL_DIR` | `--mail-directory` | `~/Library/Mail` |
| `apple_mail_version` | `APPLE_MAIL_VERSION` | `--mail-version` | `V10` |
| `apple_mail_account` | `APPLE_MAIL_ACCOUNT` | `--scope-account` | All accounts |
| `log_level` | `APPLE_MAIL_LOG_LEVEL` | None | `warn` |

Separate multiple account IDs with commas. Copy each ID exactly.
You can also use a unique name or email address if macOS supplies account details.
At startup, the app checks each selector against the macOS Accounts database.
An ID from the Mail index alone can work for `search --account` but fail at startup.
An unknown or ambiguous selector stops startup. Omit the account key for unrestricted access.

`--scope-account` applies to every tool. The older top-level `--account` option has the same effect.
`search --account` narrows one search within that scope.
`RUST_LOG` overrides the log level.

</details>

<details>
<summary>Agent instructions and scripts</summary>

The executable includes the [Apple Mail CLI skill](skills/apple-mail-cli/SKILL.md).

```sh
rusty_apple_mail_mcp skills list --json
rusty_apple_mail_mcp skills get apple-mail-cli --full
```

On success, mail commands write one JSON document to standard output.
On failure, read `error_kind` and `guidance` from the last line of standard error.
See the [exit codes and error handling guide](skills/apple-mail-cli/references/process-contract.md).

</details>

## Troubleshooting

<details>
<summary>Mail access, empty results, and incomplete content</summary>

| Symptom | Action |
| --- | --- |
| The app cannot open the database | Check Full Disk Access for the app that starts the process. Check the Mail directory and version. |
| An account ID fails at startup | Check the exact ID and access to `~/Library/Accounts/Accounts4.sqlite`. Keep the account restriction in place. |
| `config_error` | Check both configuration paths for invalid YAML, unknown keys, or a blank or null account selector. |
| `database_locked` | Wait for Mail to finish syncing. Retry the command. |
| `not_found` | Check the account and filters. Start at offset zero. |
| `partial` | Check for a continuation offset or an extraction limitation. Open the message in Mail to download missing content. |

If Mail replaces the index, restart the MCP server after sync.
Never delete, rename, or repair the Mail database or its journal files.

</details>
