//! Process-level tests for the CLI contract outside the skills command.
//!
//! These cover the data commands, so a change to the dispatch order in
//! `runner.rs` cannot silently break them.

mod shell;
mod support;

use std::process::Command;

use rusty_apple_mail_mcp::config::MailConfig;
use support::{make_test_config, make_test_db, seed_emlx_in_account, seed_emlx_in_nested_mailbox};
use tempfile::TempDir;

/// Build a command that runs the built binary.
fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_rusty_apple_mail_mcp"))
}

/// Seed a message so the search command has something to find.
///
/// The temporary directory stays alive as long as the returned value does.
fn seed_mail() -> (TempDir, String, String) {
    let (temp_dir, config) = make_test_config();
    seed_emlx_in_account(
        &config,
        "account-a",
        "INBOX",
        1,
        concat!(
            "From: alice@example.com\n",
            "To: bob@example.com\n",
            "Subject: Q3 Review\n",
            "MIME-Version: 1.0\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "\n",
            "Hello from the CLI contract test\n",
        ),
    );
    let mail_directory = config.mail_directory.display().to_string();
    let mail_version = config.mail_version.clone();
    (temp_dir, mail_directory, mail_version)
}

#[test]
fn cli_reports_the_package_version() {
    let output = cli().arg("--version").output().expect("run cli");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(env!("CARGO_PKG_VERSION")),
        "expected the package version in: {stdout}"
    );
}

#[test]
fn get_message_when_mailbox_url_contains_escapes_or_unicode_then_returns_body() {
    let cases: &[(&str, &[&str])] = &[
        ("Sent%20Items", &["Sent Items"]),
        ("%C3%89l%C3%A9ments", &["Éléments"]),
        ("E%CC%81le%CC%81ments", &["E\u{301}le\u{301}ments"]),
        ("Éléments", &["Éléments"]),
        (
            "%C3%89quipe/Notes%2520finales",
            &["Équipe", "Notes%20finales"],
        ),
    ];
    for &(url_path, segments) in cases {
        for file_stem in ["1", "1.partial"] {
            assert_get_message_body(url_path, segments, file_stem);
        }
    }
}

fn assert_get_message_body(url_path: &str, segments: &[&str], file_stem: &str) {
    let (_temp_dir, config) = seed_mailbox_message(url_path, segments, file_stem);
    let output = cli()
        .arg("--mail-directory")
        .arg(&config.mail_directory)
        .args([
            "--mail-version",
            &config.mail_version,
            "get-message",
            "--message-id",
            "1",
        ])
        .env_remove("APPLE_MAIL_ACCOUNT")
        .output()
        .expect("run get-message");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON output");
    assert_eq!(
        value["outcome"], "success",
        "{url_path} {file_stem}: {value}"
    );
    let body = value["message"]["body"].as_str().expect("message body");
    assert_eq!(
        body.trim(),
        "Synthetic mailbox body.",
        "{url_path} {file_stem}"
    );
}

fn seed_mailbox_message(
    url_path: &str,
    segments: &[&str],
    file_stem: &str,
) -> (TempDir, MailConfig) {
    seed_mailbox_message_for_url(
        &format!("imap://account-a/{url_path}"),
        "account-a",
        segments,
        file_stem,
    )
}

fn seed_mailbox_message_for_url(
    mailbox_url: &str,
    account_dir: &str,
    segments: &[&str],
    file_stem: &str,
) -> (TempDir, MailConfig) {
    let (temp_dir, config) = make_test_config();
    make_test_db(&config.envelope_db_path())
        .execute(
            "UPDATE mailboxes SET url = ?1 WHERE ROWID = 1",
            [mailbox_url],
        )
        .expect("set mailbox URL");
    seed_emlx_in_nested_mailbox(
        &config,
        account_dir,
        segments,
        file_stem,
        concat!(
            "From: alice@example.com\nMessage-ID: <msg1@mail>\n",
            "Content-Type: text/plain; charset=utf-8\n\nSynthetic mailbox body.\n",
        ),
    );
    (temp_dir, config)
}

#[test]
fn get_message_when_ews_mailbox_url_contains_unicode_then_returns_body() {
    let (_temp_dir, config) = seed_mailbox_message_for_url(
        "ews://account-b/%C3%89l%C3%A9ments%20envoy%C3%A9s",
        "account-b",
        &["Éléments envoyés"],
        "1.partial",
    );
    let output = cli()
        .arg("--mail-directory")
        .arg(&config.mail_directory)
        .args([
            "--mail-version",
            &config.mail_version,
            "get-message",
            "--message-id",
            "1",
        ])
        .env_remove("APPLE_MAIL_ACCOUNT")
        .output()
        .expect("run get-message");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON output");
    assert_eq!(value["outcome"], "success", "{value}");
    assert_eq!(
        value["message"]["body"].as_str().map(str::trim),
        Some("Synthetic mailbox body.")
    );
}

#[test]
fn get_message_when_mailbox_url_is_invalid_then_returns_partial_outcome() {
    for invalid_url in [
        "imap://account-a/%FF",
        "imap://account-a/one%2Ftwo",
        "imap://account-a/one%00two",
    ] {
        let (_temp_dir, config) = make_test_config();
        make_test_db(&config.envelope_db_path())
            .execute(
                "UPDATE mailboxes SET url = ?1 WHERE ROWID = 1",
                [invalid_url],
            )
            .expect("set invalid mailbox URL");
        let output = cli()
            .arg("--mail-directory")
            .arg(&config.mail_directory)
            .args([
                "--mail-version",
                &config.mail_version,
                "get-message",
                "--message-id",
                "1",
            ])
            .env_remove("APPLE_MAIL_ACCOUNT")
            .output()
            .expect("run get-message");
        assert!(
            output.status.success(),
            "{invalid_url}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON output");
        assert_eq!(value["outcome"], "partial", "{invalid_url}: {value}");
        assert!(value["message"]["body"].is_null(), "{invalid_url}: {value}");
    }
}

fn seed_accounts_db(home: &std::path::Path) {
    let accounts_dir = home.join("Library").join("Accounts");
    std::fs::create_dir_all(&accounts_dir).expect("accounts dir");
    let conn =
        rusqlite::Connection::open(accounts_dir.join("Accounts4.sqlite")).expect("accounts db");
    conn.execute_batch(
        r#"
        CREATE TABLE ZACCOUNTTYPE (
            Z_PK INTEGER PRIMARY KEY,
            ZIDENTIFIER TEXT,
            ZACCOUNTTYPEDESCRIPTION TEXT
        );
        CREATE TABLE ZACCOUNT (
            Z_PK INTEGER PRIMARY KEY,
            ZACCOUNTDESCRIPTION TEXT,
            ZUSERNAME TEXT,
            ZIDENTIFIER TEXT,
            ZACCOUNTTYPE INTEGER
        );
        CREATE TABLE ZACCOUNTPROPERTY (
            ZOWNER INTEGER,
            ZKEY TEXT,
            ZVALUE BLOB
        );
        INSERT INTO ZACCOUNTTYPE VALUES
            (1, 'com.apple.account.IMAP', 'IMAP'),
            (2, 'com.apple.account.Exchange', 'Exchange');
        INSERT INTO ZACCOUNT VALUES
            (1, 'Personal Gmail', 'personal@example.com', 'account-a', 1),
            (2, 'Work Email', 'user@work.example.com', 'account-b', 2);
        "#,
    )
    .expect("seed accounts db");
}

#[test]
fn get_message_and_attachment_out_of_scope_match_not_found_exit_code_and_envelope() {
    let (temp_dir, mail_directory, mail_version) = seed_mail();
    seed_accounts_db(temp_dir.path());

    let run_cli = |extra_args: &[&str]| {
        cli()
            .args([
                "--mail-directory",
                &mail_directory,
                "--mail-version",
                &mail_version,
                "--scope-account",
                "Work Email",
            ])
            .args(extra_args)
            .env("HOME", temp_dir.path())
            .env_remove("APPLE_MAIL_ACCOUNT")
            .output()
            .expect("run cli")
    };

    let parse_last_stderr = |output: &std::process::Output| -> serde_json::Value {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let last = stderr.lines().last().expect("stderr error line");
        serde_json::from_str(last).expect("JSON error envelope")
    };

    let out_of_scope = run_cli(&["get-message", "--message-id", "1"]);
    let nonexistent = run_cli(&["get-message", "--message-id", "9999"]);
    assert_eq!(out_of_scope.status.code(), Some(3));
    assert_eq!(nonexistent.status.code(), Some(3));
    assert!(out_of_scope.stdout.is_empty());
    assert!(nonexistent.stdout.is_empty());

    let scope_env = parse_last_stderr(&out_of_scope);
    let missing_env = parse_last_stderr(&nonexistent);
    assert_eq!(scope_env["error_kind"], "message_not_found");
    assert_eq!(scope_env["error_kind"], missing_env["error_kind"]);
    assert_eq!(
        scope_env["message"].as_str().unwrap().replace('1', "<ID>"),
        missing_env["message"]
            .as_str()
            .unwrap()
            .replace("9999", "<ID>")
    );

    let att_scope = run_cli(&[
        "get-attachment",
        "--message-id",
        "1",
        "--attachment-id",
        "1:0",
    ]);
    let att_missing = run_cli(&[
        "get-attachment",
        "--message-id",
        "9999",
        "--attachment-id",
        "9999:0",
    ]);
    assert_eq!(att_scope.status.code(), Some(3));
    assert_eq!(att_missing.status.code(), Some(3));
    assert_eq!(
        parse_last_stderr(&att_scope)["error_kind"],
        parse_last_stderr(&att_missing)["error_kind"]
    );

    let acct_scope = run_cli(&["search", "--account", "Personal Gmail"]);
    let acct_unknown = run_cli(&["search", "--account", "NoSuchAccount"]);
    assert_eq!(acct_scope.status.code(), Some(2));
    assert_eq!(acct_unknown.status.code(), Some(2));
    let acct_scope_env = parse_last_stderr(&acct_scope);
    let acct_unknown_env = parse_last_stderr(&acct_unknown);
    assert_eq!(acct_scope_env["error_kind"], "account_filter_invalid");
    assert_eq!(acct_scope_env["error_kind"], acct_unknown_env["error_kind"]);
    let acct_scope_msg = acct_scope_env["message"].as_str().unwrap();
    assert!(!acct_scope_msg.contains("imap://account-a"));
    assert_eq!(
        acct_scope_msg.replace("Personal Gmail", "<SELECTOR>"),
        acct_unknown_env["message"]
            .as_str()
            .unwrap()
            .replace("NoSuchAccount", "<SELECTOR>")
    );
}

#[test]
fn list_accounts_prints_json_on_stdout_and_exits_zero() {
    let (home, mail_directory, mail_version) = seed_mail();
    let output = cli()
        .env_clear()
        .env("HOME", home.path())
        .args([
            "--mail-directory",
            &mail_directory,
            "--mail-version",
            &mail_version,
            "list-accounts",
        ])
        .output()
        .expect("run cli");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).expect("json output");
    assert_eq!(value["outcome"], "success");
    assert!(
        value["accounts"].as_array().expect("accounts").len() >= 2,
        "expected the seeded accounts: {stdout}"
    );
}

#[test]
fn search_prints_json_on_stdout_and_exits_zero() {
    let (_temp_dir, mail_directory, mail_version) = seed_mail();
    let output = cli()
        .args([
            "--mail-directory",
            &mail_directory,
            "--mail-version",
            &mail_version,
            "search",
            "--subject-query",
            "Q3",
        ])
        .output()
        .expect("run cli");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).expect("json output");
    assert_eq!(value["outcome"], "success");
    assert_eq!(value["messages"].as_array().expect("messages").len(), 1);
}

#[test]
fn search_without_matches_reports_not_found_with_guidance() {
    let (_temp_dir, mail_directory, mail_version) = seed_mail();
    let output = cli()
        .args([
            "--mail-directory",
            &mail_directory,
            "--mail-version",
            &mail_version,
            "search",
            "--subject-query",
            "no such subject",
        ])
        .output()
        .expect("run cli");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).expect("json output");
    assert_eq!(value["outcome"], "not_found");
    let guidance = value["guidance"].as_str().expect("guidance");
    assert!(
        !guidance.is_empty(),
        "a not-found outcome must guide the caller"
    );
}

#[test]
fn list_accounts_without_a_mail_directory_exits_five() {
    let home = TempDir::new().expect("empty home");
    let output = accounts_cli(home.path(), &["list-accounts"]);
    assert_eq!(output.status.code(), Some(5));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let last = stderr.lines().last().expect("error line");
    let envelope: serde_json::Value = serde_json::from_str(last).expect("json error");
    assert_eq!(envelope["error_kind"], "database_not_found");
}

#[test]
fn search_without_a_filter_exits_two_with_the_error_envelope() {
    let (_temp_dir, mail_directory, mail_version) = seed_mail();
    let output = cli()
        .args([
            "--mail-directory",
            &mail_directory,
            "--mail-version",
            &mail_version,
            "search",
        ])
        .output()
        .expect("run cli");
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let last = stderr.lines().last().expect("error line");
    let envelope: serde_json::Value = serde_json::from_str(last).expect("json error");
    assert_eq!(envelope["error_kind"], "missing_filter");
}

/// Seed `count` messages that all share one receive timestamp and a subject
/// matching `TieBreak`, using row IDs 101.. so the expected page order reads
/// directly in the assertions.
///
/// The temporary directory stays alive as long as the returned value does.
fn seed_tied_receive_dates(count: i64) -> (TempDir, String, String) {
    let (temp_dir, config) = make_test_config();
    {
        let conn = rusqlite::Connection::open(config.envelope_db_path()).expect("open index");
        for rowid in 101..101 + count {
            conn.execute(
                "INSERT INTO subjects (ROWID, subject) VALUES (?1, 'TieBreak Subject')",
                [rowid],
            )
            .expect("seed subject");
            conn.execute(
                "INSERT INTO messages (ROWID, subject, sender, mailbox, date_sent, date_received, message_id) \
                 VALUES (?1, ?2, 1, 1, 700000000, 700000000, ?3)",
                rusqlite::params![rowid, rowid, format!("<tie{rowid}@mail>")],
            )
            .expect("seed message");
        }
    }
    let mail_directory = config.mail_directory.display().to_string();
    let mail_version = config.mail_version.clone();
    (temp_dir, mail_directory, mail_version)
}

/// Run `search --subject-query TieBreak` with the given extra arguments.
fn run_tied_search(mail_directory: &str, mail_version: &str, extra: &[&str]) -> serde_json::Value {
    let mut args = vec![
        "--mail-directory",
        mail_directory,
        "--mail-version",
        mail_version,
        "search",
        "--subject-query",
        "TieBreak",
        "--limit",
        "2",
    ];
    args.extend_from_slice(extra);
    let output = cli().args(&args).output().expect("run cli");
    assert_eq!(output.status.code(), Some(0), "search should exit zero");
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim()).expect("json output")
}

fn message_ids(value: &serde_json::Value) -> Vec<&str> {
    value["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|message| message["id"].as_str().expect("id"))
        .collect()
}

#[test]
fn search_when_received_dates_tie_then_pages_by_descending_id() {
    // Page order falls back to descending row ID when receive timestamps tie,
    // so a traversal over an unchanged index is stable.
    let (_temp_dir, mail_directory, mail_version) = seed_tied_receive_dates(3);

    let first = run_tied_search(&mail_directory, &mail_version, &[]);
    assert_eq!(
        message_ids(&first),
        ["103", "102"],
        "first page must be newest row ID first: {first}"
    );
    assert_eq!(
        first["has_more"].as_bool(),
        Some(true),
        "first page offers exactly one continuation: {first}"
    );
    assert_eq!(
        first["next_offset"].as_u64(),
        Some(2),
        "first page continuation offset: {first}"
    );

    let second = run_tied_search(&mail_directory, &mail_version, &["--offset", "2"]);
    assert_eq!(
        message_ids(&second),
        ["101"],
        "second page holds the remaining tied row: {second}"
    );
    assert_eq!(
        second["has_more"].as_bool(),
        Some(false),
        "second page closes the traversal: {second}"
    );
    assert!(
        second.get("next_offset").is_none(),
        "a closed page must not advertise a next offset: {second}"
    );

    // A two-row corpus fills the page exactly: it closes with no next offset.
    let (_temp_dir, mail_directory, mail_version) = seed_tied_receive_dates(2);
    let full = run_tied_search(&mail_directory, &mail_version, &[]);
    assert_eq!(
        message_ids(&full).len(),
        2,
        "exactly full page returns both rows: {full}"
    );
    assert_eq!(
        full["has_more"].as_bool(),
        Some(false),
        "an exactly full last page closes: {full}"
    );
    assert!(
        full.get("next_offset").is_none(),
        "a closed page must not advertise a next offset: {full}"
    );
}

#[test]
fn search_when_limit_is_zero_then_returns_bad_limit() {
    // A page size of zero cannot advance a traversal, so it is rejected as a
    // usage error rather than silently returning an empty page.
    let (_temp_dir, mail_directory, mail_version) = seed_mail();
    let output = cli()
        .args([
            "--mail-directory",
            &mail_directory,
            "--mail-version",
            &mail_version,
            "search",
            "--subject-query",
            "Q3",
            "--limit",
            "0",
        ])
        .output()
        .expect("run cli");
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let last = stderr.lines().last().expect("error line");
    let envelope: serde_json::Value = serde_json::from_str(last).expect("json error");
    assert_eq!(envelope["error_kind"], "bad_limit");
}

#[test]
fn search_when_offset_is_max_and_page_empty_then_closes() {
    // An offset at the top of the u32 range yields an empty page that closes
    // the traversal instead of failing the request.
    let (_temp_dir, mail_directory, mail_version) = seed_tied_receive_dates(3);
    let page = run_tied_search(
        &mail_directory,
        &mail_version,
        &["--offset", &u32::MAX.to_string()],
    );

    assert_eq!(page["outcome"].as_str(), Some("not_found"));
    assert_eq!(page["has_more"].as_bool(), Some(false));
    assert!(
        page.get("next_offset").is_none(),
        "a closed page must not advertise a next offset: {page}"
    );
    assert!(
        page["guidance"].as_str().is_some_and(|g| !g.is_empty()),
        "a closed page still guides the caller: {page}"
    );
}

#[test]
fn search_when_continuation_is_empty_then_guides_without_claiming_no_matches() {
    // An offset past the end of the Corpus yields an empty continuation that
    // closes the traversal: it names the offset instead of asking the caller
    // to broaden a search that was never tried.
    let (_temp_dir, mail_directory, mail_version) = seed_tied_receive_dates(3);
    let page = run_tied_search(&mail_directory, &mail_version, &["--offset", "10"]);

    assert_eq!(page["outcome"].as_str(), Some("not_found"));
    assert_eq!(page["has_more"].as_bool(), Some(false));
    let guidance = page["guidance"].as_str().expect("guidance");
    assert!(
        guidance.to_lowercase().contains("offset"),
        "an empty continuation must name the offset it stopped at: {guidance}"
    );
    assert!(
        !guidance.to_lowercase().contains("broaden"),
        "an empty continuation must not ask the caller to broaden: {guidance}"
    );
}

/// Seed subjects that separate literal substring matching from token matching:
/// a bracketed marker and its unbracketed near-match, LIKE metacharacters with
/// misleading near-matches, and a double-space subject.
///
/// The temporary directory stays alive as long as the returned value does.
fn seed_literal_markers() -> (TempDir, String, String) {
    let (temp_dir, config) = make_test_config();
    {
        let conn = rusqlite::Connection::open(config.envelope_db_path()).expect("open index");
        let subjects: [(i64, &str); 10] = [
            (201, "[OVERTIME] update"),
            (202, "Overtime update"),
            (203, "Q4 100% target"),
            (204, "Q4 100 target"),
            (205, "x a_b y"),
            (206, "x aZb y"),
            (207, "note back\\slash done"),
            (208, "note backslash done"),
            (209, "double  space marker"),
            (210, "double space marker"),
        ];
        for (rowid, subject) in subjects {
            conn.execute(
                "INSERT INTO subjects (ROWID, subject) VALUES (?1, ?2)",
                rusqlite::params![rowid, subject],
            )
            .expect("seed subject");
            conn.execute(
                "INSERT INTO messages (ROWID, subject, sender, mailbox, date_sent, date_received, message_id) \
                 VALUES (?1, ?2, 1, 1, 700000000, 700000000, ?3)",
                rusqlite::params![rowid, rowid, format!("<marker{rowid}@mail>")],
            )
            .expect("seed message");
        }
    }
    let mail_directory = config.mail_directory.display().to_string();
    let mail_version = config.mail_version.clone();
    (temp_dir, mail_directory, mail_version)
}

/// Run `search` with the given arguments and return the parsed JSON response.
fn run_search(mail_directory: &str, mail_version: &str, extra: &[&str]) -> serde_json::Value {
    let mut args = vec![
        "--mail-directory",
        mail_directory,
        "--mail-version",
        mail_version,
        "search",
    ];
    args.extend_from_slice(extra);
    let output = cli().args(&args).output().expect("run cli");
    assert_eq!(
        output.status.code(),
        Some(0),
        "search should exit zero: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim()).expect("json output")
}

/// Run `search` with arguments that are expected to fail, and return the JSON
/// error envelope written to stderr.
fn run_search_failure(
    mail_directory: &str,
    mail_version: &str,
    extra: &[&str],
) -> serde_json::Value {
    let mut args = vec![
        "--mail-directory",
        mail_directory,
        "--mail-version",
        mail_version,
        "search",
    ];
    args.extend_from_slice(extra);
    let output = cli().args(&args).output().expect("run cli");
    assert_eq!(
        output.status.code(),
        Some(2),
        "search should exit two: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "a failed search writes nothing to stdout"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let last = stderr.lines().last().expect("error line");
    serde_json::from_str(last).expect("json error envelope")
}

/// Run `search --subject-query <query>` with an optional `--subject-match`
/// mode and return the parsed JSON response.
fn run_marker_search(
    mail_directory: &str,
    mail_version: &str,
    query: &str,
    mode: Option<&str>,
) -> serde_json::Value {
    let mut args = vec!["--subject-query", query];
    if let Some(mode) = mode {
        args.extend(["--subject-match", mode]);
    }
    run_search(mail_directory, mail_version, &args)
}

#[test]
fn search_when_literal_marker_is_requested_then_preserves_brackets() {
    // Literal mode keeps the punctuation of the marker instead of splitting it
    // into tokens, so only the bracketed subject matches. Token/default mode
    // still splits the marker and therefore also matches the near-row.
    let (_temp_dir, mail_directory, mail_version) = seed_literal_markers();

    let literal = run_marker_search(
        &mail_directory,
        &mail_version,
        "[OVERTIME] update",
        Some("literal"),
    );
    assert_eq!(
        message_ids(&literal),
        ["201"],
        "literal mode must keep the brackets: {literal}"
    );

    // SQLite's LIKE is ASCII case-insensitive by default, so the lowercase
    // spelling of the marker matches the same stored subject.
    let lower = run_marker_search(
        &mail_directory,
        &mail_version,
        "[overtime] update",
        Some("literal"),
    );
    assert_eq!(
        message_ids(&lower),
        ["201"],
        "literal matching must be ASCII case-insensitive: {lower}"
    );

    let tokens = run_marker_search(&mail_directory, &mail_version, "[OVERTIME] update", None);
    let mut token_ids = message_ids(&tokens);
    token_ids.sort_unstable();
    assert_eq!(
        token_ids,
        ["201", "202"],
        "token/default mode must still match the unbracketed near-row: {tokens}"
    );

    // Nonblank whitespace inside the query is preserved, not collapsed: the
    // double-space subject matches only the double-space query.
    let spaced = run_marker_search(
        &mail_directory,
        &mail_version,
        "double  space",
        Some("literal"),
    );
    assert_eq!(
        message_ids(&spaced),
        ["209"],
        "literal mode must preserve the double space: {spaced}"
    );
}

#[test]
fn search_when_literal_contains_like_specials_then_matches_only_exact_text() {
    // `%`, `_` and `\` are LIKE metacharacters. Literal mode must treat them
    // as plain text instead of letting them widen the match to a near-row.
    let (_temp_dir, mail_directory, mail_version) = seed_literal_markers();

    let percent = run_marker_search(&mail_directory, &mail_version, "100%", Some("literal"));
    assert_eq!(
        message_ids(&percent),
        ["203"],
        "an unescaped % would also match the near-row without the percent: {percent}"
    );

    let underscore = run_marker_search(&mail_directory, &mail_version, "a_b", Some("literal"));
    assert_eq!(
        message_ids(&underscore),
        ["205"],
        "an unescaped _ would also match the near-row with any single character: {underscore}"
    );

    let backslash = run_marker_search(
        &mail_directory,
        &mail_version,
        "back\\slash",
        Some("literal"),
    );
    assert_eq!(
        message_ids(&backslash),
        ["207"],
        "an unescaped \\ would not match the stored backslash: {backslash}"
    );
}

#[test]
fn search_when_literal_has_no_nonblank_subject_then_rejects_input() {
    let (_temp_dir, mail_directory, mail_version) = seed_mail();

    // The match mode is not a Filter, so a literal request on its own still
    // fails the required-Filter rule.
    let missing = run_search_failure(
        &mail_directory,
        &mail_version,
        &["--subject-match", "literal"],
    );
    assert_eq!(missing["error_kind"], "missing_filter", "{missing}");
    let missing_subject = run_search_failure(
        &mail_directory,
        &mail_version,
        &["--subject-match", "literal", "--sender", "alice"],
    );
    assert_eq!(
        missing_subject["error_kind"], "usage_error",
        "{missing_subject}"
    );

    // An empty or whitespace-only subject can never become a literal match:
    // degrading it to tokens would silently widen the search.
    for blank in ["", "   ", "\t "] {
        let rejected = run_search_failure(
            &mail_directory,
            &mail_version,
            &["--subject-match", "literal", "--subject-query", blank],
        );
        assert_eq!(
            rejected["error_kind"], "usage_error",
            "blank {blank:?} must be rejected: {rejected}"
        );
        assert!(
            rejected["message"]
                .as_str()
                .unwrap_or_default()
                .contains("literal"),
            "the rejection must name the literal mode: {rejected}"
        );
    }

    // An unknown mode never reaches the query layer.
    let unknown = cli()
        .args([
            "--mail-directory",
            &mail_directory,
            "--mail-version",
            &mail_version,
            "search",
            "--subject-query",
            "Q3",
            "--subject-match",
            "fuzzy",
        ])
        .output()
        .expect("run cli");
    assert_eq!(unknown.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(
        stderr.contains("fuzzy"),
        "an unknown mode must be reported back: {stderr}"
    );
}

#[test]
fn search_when_literal_is_combined_with_other_filters_then_ands_them() {
    let (_temp_dir, mail_directory, mail_version) = seed_mail();

    // Every Filter must hold: only message 1 sits in this account's mailbox
    // with this subject.
    let matched = run_search(
        &mail_directory,
        &mail_version,
        &[
            "--subject-match",
            "literal",
            "--subject-query",
            "Q3 Review",
            "--mailbox",
            "account-a",
        ],
    );
    assert_eq!(message_ids(&matched), ["1"], "{matched}");

    // The subject still matches message 1, but the mailbox Filter points at
    // the other account: the traversal closes instead of widening to the
    // matching subject.
    let excluded = run_search(
        &mail_directory,
        &mail_version,
        &[
            "--subject-match",
            "literal",
            "--subject-query",
            "Q3 Review",
            "--mailbox",
            "ews",
        ],
    );
    assert_eq!(
        excluded["outcome"].as_str(),
        Some("not_found"),
        "mailbox Filters must AND with a literal subject: {excluded}"
    );
    assert!(message_ids(&excluded).is_empty(), "{excluded}");
}

#[test]
fn search_help_documents_the_subject_match_mode() {
    let output = cli().args(["search", "--help"]).output().expect("run cli");
    assert_eq!(output.status.code(), Some(0));
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(
        help.contains("--subject-match"),
        "the runtime search help must document --subject-match: {help}"
    );
    assert!(
        help.contains("literal"),
        "the runtime search help must document the literal mode: {help}"
    );
}

#[test]
fn search_executes_the_documented_literal_recipe() {
    // The skill document is the contract an installed agent actually reads, so
    // the test runs the recipe it documents rather than a private copy.
    let (_temp_dir, mail_directory, mail_version) = seed_literal_markers();

    let recipes = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("skills/apple-mail-cli/references/cli-recipes.md"),
    )
    .expect("read cli-recipes");
    let recipe = recipes
        .lines()
        .map(str::trim)
        .find(|line| line.contains("--subject-match literal"))
        .expect("the skill documents a literal recipe");
    let recipe_args = shell::shell_arguments(recipe);
    assert_eq!(
        recipe_args.first().map(String::as_str),
        Some("rusty_apple_mail_mcp"),
        "the recipe must invoke the documented binary: {recipe}"
    );

    let mut args = vec![
        "--mail-directory".to_string(),
        mail_directory,
        "--mail-version".to_string(),
        mail_version,
    ];
    args.extend(recipe_args.into_iter().skip(1));
    let output = cli().args(&args).output().expect("run cli");
    assert_eq!(
        output.status.code(),
        Some(0),
        "the documented recipe must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let page: serde_json::Value = serde_json::from_str(stdout.trim()).expect("json output");
    assert_eq!(
        message_ids(&page),
        ["201"],
        "the documented literal recipe must match only the bracketed subject: {page}"
    );
}

/// Seed a corpus that separates the Page size from the Corpus count.
///
/// Three rows sit in `account-a` (two share one RFC `Message-ID`) and one sits
/// in `account-b`, all matching `Count Marker`. One more row answers the
/// documented `invoice` recipe. Row IDs start at 301 so the expected order
/// reads directly in the assertions.
fn seed_counted_mail() -> (TempDir, String, String) {
    let (temp_dir, config) = make_test_config();
    {
        let conn = rusqlite::Connection::open(config.envelope_db_path()).expect("open index");
        let rows: [(i64, i64, &str); 4] = [
            (301, 1, "<dup@mail>"),
            (302, 1, "<dup@mail>"),
            (303, 1, "<third@mail>"),
            (304, 2, "<outside@mail>"),
        ];
        for (rowid, mailbox, header) in rows {
            conn.execute(
                "INSERT INTO subjects (ROWID, subject) VALUES (?1, 'Count Marker')",
                [rowid],
            )
            .expect("seed subject");
            conn.execute(
                "INSERT INTO message_global_data (ROWID, message_id, message_id_header) \
                 VALUES (?1, ?1, ?2)",
                rusqlite::params![rowid, header],
            )
            .expect("seed global data");
            conn.execute(
                "INSERT INTO messages (ROWID, subject, sender, mailbox, date_sent, date_received, message_id, global_message_id) \
                 VALUES (?1, ?1, NULL, ?2, 1678307200, 1678307200, ?3, ?1)",
                rusqlite::params![rowid, mailbox, header],
            )
            .expect("seed message");
        }

        // Give one row a sender and push another outside the tested date range.
        conn.execute("UPDATE messages SET sender = 1 WHERE ROWID = 301", [])
            .expect("assign sender");
        conn.execute(
            "UPDATE messages SET date_sent = 1778307200, date_received = 1778307200 WHERE ROWID = 304",
            [],
        )
        .expect("move row outside the date range");

        // One row answers the documented `--subject-query "invoice"` recipe.
        conn.execute(
            "INSERT INTO subjects (ROWID, subject) VALUES (305, 'Invoice')",
            [],
        )
        .expect("seed invoice subject");
        conn.execute(
            "INSERT INTO message_global_data (ROWID, message_id, message_id_header) \
             VALUES (305, 305, '<invoice@mail>')",
            [],
        )
        .expect("seed invoice global data");
        conn.execute(
            "INSERT INTO messages (ROWID, subject, sender, mailbox, date_sent, date_received, message_id, global_message_id) \
             VALUES (305, 305, NULL, 1, 1678307200, 1678307200, '<invoice@mail>', 305)",
            [],
        )
        .expect("seed invoice message");
    }
    let mail_directory = config.mail_directory.display().to_string();
    let mail_version = config.mail_version.clone();
    (temp_dir, mail_directory, mail_version)
}

#[test]
fn search_when_total_requested_then_counts_the_corpus_before_paging() {
    let (_temp_dir, mail_directory, mail_version) = seed_counted_mail();

    let counted = run_search(
        &mail_directory,
        &mail_version,
        &[
            "--subject-query",
            "Count Marker",
            "--limit",
            "2",
            "--include-total",
        ],
    );
    assert_eq!(
        counted["total_matches"].as_u64(),
        Some(4),
        "the count covers the Corpus, not the Page or distinct headers: {counted}"
    );
    assert_eq!(
        message_ids(&counted).len(),
        2,
        "the Page still honours its limit: {counted}"
    );
    assert_eq!(counted["has_more"].as_bool(), Some(true));
    assert_eq!(counted["next_offset"].as_u64(), Some(2));

    // An ordinary response omits the field entirely instead of sending null.
    let ordinary = run_search(
        &mail_directory,
        &mail_version,
        &["--subject-query", "Count Marker", "--limit", "2"],
    );
    assert!(
        ordinary.get("total_matches").is_none(),
        "an ordinary Page must not carry a count: {ordinary}"
    );
}

#[test]
fn search_when_total_and_mailbox_filter_then_counts_the_same_eligibility() {
    let (_temp_dir, mail_directory, mail_version) = seed_counted_mail();

    let counted = run_search(
        &mail_directory,
        &mail_version,
        &[
            "--subject-query",
            "Count Marker",
            "--mailbox",
            "account-b",
            "--include-total",
        ],
    );
    assert_eq!(message_ids(&counted), ["304"]);
    assert_eq!(
        counted["total_matches"].as_u64(),
        Some(1),
        "the count must apply the Mailbox Filter: {counted}"
    );
}

#[test]
fn search_when_total_requested_and_no_matches_then_returns_zero() {
    let (_temp_dir, mail_directory, mail_version) = seed_counted_mail();

    let page = run_search(
        &mail_directory,
        &mail_version,
        &["--subject-query", "No Such Subject", "--include-total"],
    );
    assert_eq!(page["outcome"].as_str(), Some("not_found"));
    assert_eq!(
        page["total_matches"].as_u64(),
        Some(0),
        "a requested count is present even when it is zero: {page}"
    );
    assert!(message_ids(&page).is_empty());
}

#[test]
fn search_when_offset_is_out_of_range_then_returns_positive_total_with_empty_page() {
    let (_temp_dir, mail_directory, mail_version) = seed_counted_mail();

    let page = run_search(
        &mail_directory,
        &mail_version,
        &[
            "--subject-query",
            "Count Marker",
            "--limit",
            "2",
            "--offset",
            "4",
            "--include-total",
        ],
    );
    assert_eq!(page["outcome"].as_str(), Some("not_found"));
    assert!(message_ids(&page).is_empty());
    assert_eq!(page["has_more"].as_bool(), Some(false));
    assert!(
        page.get("next_offset").is_none(),
        "an empty continuation closes: {page}"
    );
    assert_eq!(
        page["total_matches"].as_u64(),
        Some(4),
        "the count still describes the nonempty Corpus: {page}"
    );
    assert!(
        page["guidance"]
            .as_str()
            .is_some_and(|guidance| guidance.contains("offset")),
        "the guidance must name the offset: {page}"
    );
}

#[test]
fn search_include_total_alone_is_not_a_filter() {
    let (_temp_dir, mail_directory, mail_version) = seed_counted_mail();

    let rejected = run_search_failure(&mail_directory, &mail_version, &["--include-total"]);
    assert_eq!(rejected["error_kind"], "missing_filter", "{rejected}");
}

#[test]
fn search_when_literal_and_total_then_the_count_uses_the_literal_predicate() {
    let (_temp_dir, mail_directory, mail_version) = seed_literal_markers();

    let page = run_search(
        &mail_directory,
        &mail_version,
        &[
            "--subject-match",
            "literal",
            "--subject-query",
            "[OVERTIME] update",
            "--include-total",
        ],
    );
    assert_eq!(
        message_ids(&page),
        ["201"],
        "literal mode must keep the brackets: {page}"
    );
    assert_eq!(
        page["total_matches"].as_u64(),
        Some(1),
        "the count must use the same literal predicate as the Page: {page}"
    );
}

#[test]
fn search_when_total_and_date_filter_then_counts_the_same_eligibility() {
    let (_temp_dir, mail_directory, mail_version) = seed_counted_mail();

    let counted = run_search(
        &mail_directory,
        &mail_version,
        &[
            "--subject-query",
            "Count Marker",
            "--date-to",
            "2024-01-01",
            "--include-total",
        ],
    );
    assert_eq!(
        message_ids(&counted).len(),
        3,
        "the date Filter excludes the 1995 row: {counted}"
    );
    assert_eq!(
        counted["total_matches"].as_u64(),
        Some(3),
        "the count applies the same date Filter as the Page: {counted}"
    );
}

#[test]
fn search_when_total_and_sender_filter_then_counts_the_same_eligibility() {
    let (_temp_dir, mail_directory, mail_version) = seed_counted_mail();

    let counted = run_search(
        &mail_directory,
        &mail_version,
        &[
            "--subject-query",
            "Count Marker",
            "--sender",
            "alice@example.com",
            "--include-total",
        ],
    );
    assert_eq!(message_ids(&counted), ["301"]);
    assert_eq!(
        counted["total_matches"].as_u64(),
        Some(1),
        "the count applies the same sender Filter as the Page: {counted}"
    );
}

#[test]
fn search_executes_the_documented_total_recipe() {
    let (_temp_dir, mail_directory, mail_version) = seed_counted_mail();

    let recipes = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("skills/apple-mail-cli/references/cli-recipes.md"),
    )
    .expect("read cli-recipes");
    let recipe = recipes
        .lines()
        .map(str::trim)
        .find(|line| line.contains("--include-total"))
        .expect("the skill documents a count recipe");
    let recipe_args = shell::shell_arguments(recipe);
    assert_eq!(
        recipe_args.first().map(String::as_str),
        Some("rusty_apple_mail_mcp"),
        "the recipe must invoke the documented binary: {recipe}"
    );

    let mut args = vec![
        "--mail-directory".to_string(),
        mail_directory,
        "--mail-version".to_string(),
        mail_version,
    ];
    args.extend(recipe_args.into_iter().skip(1));
    let output = cli().args(&args).output().expect("run cli");
    assert_eq!(
        output.status.code(),
        Some(0),
        "the documented count recipe must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let page: serde_json::Value = serde_json::from_str(stdout.trim()).expect("json output");
    assert_eq!(message_ids(&page), ["305"], "{page}");
    assert_eq!(
        page["total_matches"].as_u64(),
        Some(1),
        "the documented recipe must return the exact count: {page}"
    );
}

#[test]
fn search_when_participant_has_no_matches_then_guidance_names_the_participant() {
    let (_temp_dir, mail_directory, mail_version) = seed_mail();

    let page = run_search(
        &mail_directory,
        &mail_version,
        &["--participant", "nobody@example.com"],
    );

    assert_eq!(page["outcome"].as_str(), Some("not_found"));
    let guidance = page["guidance"].as_str().expect("guidance");
    assert!(
        guidance.contains("participant"),
        "the empty Page must name the participant Filter: {guidance}"
    );
}

#[test]
fn get_message_when_only_another_account_has_the_file_then_withholds_content() {
    let (home, config) = make_test_config();
    seed_accounts_db(home.path());
    seed_emlx_in_account(
        &config,
        "account-b",
        "INBOX",
        1,
        "Message-ID: <msg1@mail>\nSubject: Private\n\nOther account body",
    );
    let output = cli()
        .env("HOME", home.path())
        .env_remove("APPLE_MAIL_ACCOUNT")
        .arg("--mail-directory")
        .arg(home.path())
        .args([
            "--mail-version",
            "V10",
            "--scope-account",
            "Personal Gmail",
            "get-message",
            "--message-id",
            "1",
        ])
        .output()
        .expect("get message");
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("message");
    assert_eq!(value["outcome"], "partial");
    assert!(value["message"]["body"].is_null());
}

#[test]
fn canonical_filter_works_without_accounts_database() {
    let (home, directory, version) = seed_mail();
    let output = cli()
        .env("HOME", home.path())
        .env_remove("APPLE_MAIL_ACCOUNT")
        .args([
            "--mail-directory",
            &directory,
            "--mail-version",
            &version,
            "search",
            "--account",
            "imap://account-a",
            "--include-total",
        ])
        .output()
        .expect("search");
    let page: serde_json::Value = serde_json::from_slice(&output.stdout).expect("search page");
    assert_eq!(page["total_matches"], 1);
    assert_eq!(page["messages"][0]["id"], "1");
}

mod mcp_stdio {
    use super::*;
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, Stdio};

    struct Session {
        child: Child,
        output: std::sync::mpsc::Receiver<String>,
        _home: TempDir,
        last_id: u64,
    }

    impl Drop for Session {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Session {
        fn start() -> Self {
            Self::with_mail(seed_mail())
        }

        fn with_mail((home, directory, version): (TempDir, String, String)) -> Self {
            seed_accounts_db(home.path());
            let mut child = cli()
                .env_clear()
                .env("HOME", home.path())
                .args(["--mail-directory", &directory, "--mail-version", &version])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("MCP process");
            let reader = BufReader::new(child.stdout.take().expect("stdout"));
            let (send, output) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                for line in reader.lines().map_while(Result::ok) {
                    if send.send(line).is_err() {
                        break;
                    }
                }
            });
            Self {
                child,
                output,
                _home: home,
                last_id: 0,
            }
        }

        fn request(&mut self, method: &str, mut params: Value) -> Value {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion":"2026-07-28",
                "io.modelcontextprotocol/clientInfo":{"name":"contract","version":"1"},
                "io.modelcontextprotocol/clientCapabilities":{}
            });
            self.exchange(method, params)
        }

        fn exchange(&mut self, method: &str, params: Value) -> Value {
            self.last_id += 1;
            let request =
                json!({"jsonrpc":"2.0","id":self.last_id,"method":method,"params":params});
            writeln!(self.child.stdin.as_mut().expect("stdin"), "{request}").expect("write");
            let line = self
                .output
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("timely MCP response");
            let reply: Value = serde_json::from_str(&line).expect("JSON-RPC");
            assert_eq!(reply["id"], self.last_id);
            assert_eq!(reply["jsonrpc"], "2.0");
            reply
        }
    }

    #[test]
    fn version_errors_and_legacy_handshake_are_interoperable() {
        let mut server = Session::start();
        let reply = server.exchange(
            "server/discover",
            json!({"_meta":{
                "io.modelcontextprotocol/protocolVersion":"2099-01-01",
                "io.modelcontextprotocol/clientInfo":{"name":"contract","version":"1"},
                "io.modelcontextprotocol/clientCapabilities":{}
            }}),
        );
        assert_eq!(reply["error"]["code"], -32022);
        assert!(
            reply["error"]["data"]["supported"]
                .as_array()
                .expect("versions")
                .contains(&json!("2026-07-28"))
        );
        let mut legacy = Session::start();
        let hello = legacy.exchange(
            "initialize",
            json!({
                "protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"legacy","version":"1"}
            }),
        );
        assert_eq!(hello["result"]["protocolVersion"], "2025-11-25");
        let ready = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        writeln!(legacy.child.stdin.as_mut().expect("stdin"), "{ready}").expect("notify");
        let tools = legacy.exchange("tools/list", json!({}));
        assert_eq!(
            tools["result"]["tools"]
                .as_array()
                .expect("legacy tools")
                .len(),
            4
        );
    }

    #[test]
    fn discovery_and_search_work_without_initialize() {
        let mut server = Session::start();
        let reply = server.request("server/discover", json!({}));
        assert!(
            reply["result"]["supportedVersions"]
                .as_array()
                .unwrap()
                .contains(&json!("2026-07-28"))
        );
        let list = server.request("tools/list", json!({}));
        let tools = list["result"]["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), 4);
        for tool in tools {
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
            assert_eq!(tool["outputSchema"]["type"], "object");
        }
        let reply=server.request("tools/call",json!({"name":"search_messages","arguments":{"subject_query":"Q3","include_total":true}}));
        let result = &reply["result"];
        assert_eq!(result["resultType"], "complete");
        assert_eq!(result["structuredContent"]["total_matches"], 1);
        let text = result["content"][0]["text"].as_str().expect("text");
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap(),
            result["structuredContent"]
        );
    }

    #[test]
    fn first_dates_after_initial_mail_sync_agree_with_the_search_filter() {
        let mail = seed_mail();
        let db = mail.0.path().join("V10/MailData/Envelope Index");
        let writer = make_test_db(&db);
        writer
            .execute("UPDATE messages SET date_sent=NULL, date_received=NULL", [])
            .expect("undated rows");
        let mut server = Session::with_mail(mail);
        let inventory =
            server.request("tools/call", json!({"name":"list_accounts","arguments":{}}));
        assert_eq!(
            inventory["result"]["structuredContent"]["outcome"],
            "success"
        );
        writer
            .execute(
                "UPDATE messages SET date_sent=748051200, date_received=748051200 WHERE ROWID=1",
                [],
            )
            .expect("sync");
        let page = server.request("tools/call",json!({"name":"search_messages","arguments":{"date_from":"2024-09-15","date_to":"2024-09-15","include_total":true}}));
        let content = &page["result"]["structuredContent"];
        assert_eq!(content["total_matches"], 1);
        assert_eq!(content["messages"][0]["date_sent"], "2024-09-15T00:00Z");
        let detail = server.request(
            "tools/call",
            json!({"name":"get_message","arguments":{"message_id":"1","include_recipients":true}}),
        );
        let message = &detail["result"]["structuredContent"]["message"];
        assert_eq!(message["date_received"], "2024-09-15T00:00Z");
        assert_eq!(message["date_sent"], content["messages"][0]["date_sent"]);
    }

    #[test]
    fn dates_recover_when_a_newer_sample_disambiguates_the_epoch() {
        assert_date_recovery(1_104_537_600, "2005-01-01T00:00Z");
        assert_date_recovery(694_224_000, "1992-01-01T00:00Z");
    }

    fn assert_date_recovery(timestamp: i64, expected: &str) {
        let mail = seed_mail();
        let writer = make_test_db(&mail.0.path().join("V10/MailData/Envelope Index"));
        writer
            .execute(
                "UPDATE messages SET date_sent=?1, date_received=?1",
                [timestamp],
            )
            .expect("old mail");
        let mut server = Session::with_mail(mail);
        let first = server.request(
            "tools/call",
            json!({"name":"get_message","arguments":{"message_id":"1"}}),
        );
        assert_eq!(first["result"]["structuredContent"]["message"]["id"], "1");
        writer
            .execute(
                "UPDATE messages SET date_sent=1726358400,date_received=1726358400 WHERE ROWID=2",
                [],
            )
            .expect("recent mail");
        let page = server.request("tools/call",json!({"name":"search_messages","arguments":{"date_from":"2024-09-15","date_to":"2024-09-15","include_total":true}}));
        let content = &page["result"]["structuredContent"];
        assert_eq!(content["total_matches"], 1);
        assert_eq!(content["messages"][0]["date_sent"], "2024-09-15T00:00Z");
        let detail = server.request(
            "tools/call",
            json!({"name":"get_message","arguments":{"message_id":"1"}}),
        );
        assert_eq!(
            detail["result"]["structuredContent"]["message"]["date_received"],
            expected
        );
    }

    #[test]
    fn unscoped_account_filter_uses_discovery_metadata_over_stdio() {
        let mut server = Session::start();
        let reply = server.request("tools/call", json!({"name":"list_accounts","arguments":{}}));
        let accounts = reply["result"]["structuredContent"]["accounts"]
            .as_array()
            .expect("accounts");
        let account = accounts
            .iter()
            .find(|row| row["account_id"] == "imap://account-a")
            .expect("account");
        for key in ["account_name", "email"] {
            let filter = account[key].as_str().expect("metadata");
            let reply = server.request(
                "tools/call",
                json!({"name":"search_messages","arguments":{"account":filter}}),
            );
            assert_eq!(
                reply["result"]["structuredContent"]["messages"][0]["id"],
                "1"
            );
        }
    }

    #[test]
    fn direct_calls_separate_protocol_and_execution_errors() {
        let mut server = Session::start();
        for args in [
            json!({"name":"get_message","arguments":{"message_id":"99999"}}),
            json!({"name":"get_message","arguments":{"message_id":"1", "limit":0}}),
            json!({"name":"get_message","arguments":{"message_id":"1", "include_body":false, "offset":1}}),
            json!({"name":"search_messages","arguments":{"subject_query":"Q3", "searchText":"bad"}}),
            json!({"name":"search_messages","arguments":{"mailbox":"  "}}),
            json!({"name":"search_messages","arguments":{"limit":0,"sender":"alice"}}),
        ] {
            let reply = server.request("tools/call", args);
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            assert!(reply.get("error").is_none());
        }
        let reply = server.request("tools/call", json!({"name":"unknown","arguments":{}}));
        assert_eq!(reply["error"]["code"], -32600);
    }
}

#[test]
fn invalid_yaml_scope_cannot_fall_back_to_unrestricted_mail() {
    let (home, directory, version) = seed_mail();
    let folder = home.path().join(".config/rusty_apple_mail_mcp");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("config.yaml");
    let assert_closed = || {
        let reply = cli()
            .env_clear()
            .env("HOME", home.path())
            .args([
                "--mail-directory",
                &directory,
                "--mail-version",
                &version,
                "list-accounts",
            ])
            .output()
            .unwrap();
        assert_eq!(reply.status.code(), Some(5));
        assert!(reply.stdout.is_empty());
        let stderr = String::from_utf8(reply.stderr).unwrap();
        assert!(!stderr.contains("private"));
        let error: serde_json::Value =
            serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
        assert_eq!(error["error_kind"], "config_error");
    };
    for invalid in [
        "apple_mail_account: [private",
        "apple_mail_acount: private",
        "apple_mail_account: null",
        "apple_mail_account:",
        "apple_mail_account: ''",
    ] {
        std::fs::write(&path, invalid).unwrap();
        assert_closed();
    }
    std::fs::write(&path, [0xff, 0xff]).unwrap();
    assert_closed();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_closed();
    #[cfg(unix)]
    {
        std::fs::remove_dir(&path).unwrap();
        std::os::unix::fs::symlink(folder.join("missing"), &path).unwrap();
        assert_closed();
    }
}

#[test]
fn search_rejects_empty_filters_and_reversed_dates() {
    let (_home, dir, version) = seed_mail();
    for flag in ["--subject-query", "--mailbox", "--sender", "--participant"] {
        let error = run_search_failure(&dir, &version, &[flag, "  "]);
        assert_eq!(error["error_kind"], "usage_error");
    }
    let error = run_search_failure(
        &dir,
        &version,
        &["--date-from", "2026-01-02", "--date-to", "2026-01-01"],
    );
    assert_eq!(error["error_kind"], "bad_date");
}

#[test]
fn message_content_switches_accept_explicit_false_and_bare_flags() {
    let (_home, dir, version) = seed_mail();
    let read = |flags: &[&str]| {
        let out = cli()
            .args([
                "--mail-directory",
                &dir,
                "--mail-version",
                &version,
                "get-message",
                "--message-id",
                "1",
            ])
            .args(flags)
            .output()
            .expect("cli");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("message")
    };
    let default = read(&[]);
    assert!(default["message"]["body"].is_string());
    assert_eq!(read(&["--include-attachments-summary", "false"]), default);
    assert_eq!(
        read(&["--include-body", "--include-attachments-summary"]),
        default
    );
    let meta = read(&[
        "--include-body=false",
        "--include-attachments-summary=false",
    ]);
    assert!(meta["message"]["body"].is_null());
    assert!(meta["window"].is_null());
}

fn assert_failure(args: &[&str], code: i32, kind: &str) {
    let (home, directory, version) = seed_mail();
    let out = cli()
        .args(["--mail-directory", &directory, "--mail-version", &version])
        .args(args)
        .env("HOME", home.path())
        .env_remove("APPLE_MAIL_ACCOUNT")
        .output()
        .expect("cli");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(code), "{stderr}");
    assert!(out.stdout.is_empty());
    let last = stderr.lines().last().expect("error line");
    let err: serde_json::Value = serde_json::from_str(last).expect("JSON error");
    assert_eq!(err["error_kind"], kind, "{stderr}");
    assert_eq!(err["status"], "error");
}

#[test]
fn syntax_errors_obey_the_process_contract() {
    assert_failure(&["search", "--subject-match", "BAD"], 2, "usage_error");
    assert_failure(&["get-message", "--unknown"], 2, "usage_error");
}

#[test]
fn attachment_errors_identify_the_invalid_parameter() {
    for id in ["broken", "2:0"] {
        assert_failure(
            &["get-attachment", "--message-id", "1", "--attachment-id", id],
            2,
            "bad_attachment_id",
        );
    }
}

#[test]
fn unavailable_body_is_an_io_failure() {
    assert_failure(
        &[
            "get-attachment",
            "--message-id",
            "2",
            "--attachment-id",
            "2:0",
        ],
        1,
        "io_failure",
    );
}

#[test]
fn echoed_user_values_cannot_change_error_kind() {
    assert_failure(
        &["search", "--account", "limit must be fixed"],
        2,
        "account_filter_invalid",
    );
    assert_failure(&["search", "--date-from", "Account filter"], 2, "bad_date");
}

#[test]
fn content_limit_of_zero_is_rejected_before_io() {
    assert_failure(
        &["get-message", "--message-id", "1", "--limit", "0"],
        2,
        "bad_limit",
    );
    assert_failure(
        &[
            "get-attachment",
            "--message-id",
            "1",
            "--attachment-id",
            "1:0",
            "--limit",
            "0",
        ],
        2,
        "bad_limit",
    );
}

#[test]
fn version_cannot_escape_the_configured_mail_directory() {
    let (home, directory, _) = seed_mail();
    for version in [format!("{directory}/V10"), "V10/../V10".into(), ".".into()] {
        let out = cli()
            .args([
                "--mail-directory",
                &directory,
                "--mail-version",
                &version,
                "list-accounts",
            ])
            .env("HOME", home.path())
            .env_remove("APPLE_MAIL_ACCOUNT")
            .output()
            .expect("cli");
        assert_eq!(out.status.code(), Some(5));
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("config_error"));
    }
}

fn isolated_inventory(config: &MailConfig) -> std::process::Output {
    cli()
        .env_clear()
        .env("HOME", &config.mail_directory)
        .arg("--mail-directory")
        .arg(&config.mail_directory)
        .args([
            "--mail-version",
            &config.mail_version,
            "list-accounts",
            "--include-mailboxes",
        ])
        .output()
        .expect("run inventory")
}

fn assert_inventory_count(config: &MailConfig, expected: i64) {
    let output = isolated_inventory(config);
    assert!(output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).expect("inventory");
    let account = result["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .find(|a| a["account_id"] == "imap://account-a")
        .expect("account");
    assert_eq!(account["message_count"], expected);
    assert_eq!(account["mailboxes"][0]["message_count"], expected);
}

fn assert_healthy_index(writer: &rusqlite::Connection) {
    let integrity: String = writer
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .expect("integrity");
    assert_eq!(integrity, "ok");
    let violations: i64 = writer
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })
        .expect("foreign keys");
    assert_eq!(violations, 0);
}

#[test]
fn cli_observes_only_committed_mail_across_rollback_and_wal() {
    for mode in ["DELETE", "WAL"] {
        let (_home, config) = make_test_config();
        let writer = make_test_db(&config.envelope_db_path());
        writer
            .pragma_update(None, "journal_mode", mode)
            .expect("mode");
        writer.execute_batch("PRAGMA wal_autocheckpoint=0; BEGIN IMMEDIATE; UPDATE messages SET mailbox=2 WHERE ROWID=1").expect("pending move");
        assert_inventory_count(&config, 1);
        writer.execute_batch("ROLLBACK").expect("rollback");
        assert_inventory_count(&config, 1);
        writer
            .execute_batch("BEGIN IMMEDIATE; UPDATE messages SET mailbox=2 WHERE ROWID=1; COMMIT")
            .expect("move");
        assert_inventory_count(&config, 0);
        let current: String = writer
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .expect("journal");
        assert!(current.eq_ignore_ascii_case(mode));
        assert_healthy_index(&writer);
    }
}

#[test]
fn cli_leaves_an_exclusive_writer_untouched_and_recovers_after_release() {
    let (_home, config) = make_test_config();
    let writer = make_test_db(&config.envelope_db_path());
    writer.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE; UPDATE messages SET mailbox=2 WHERE ROWID=1").expect("exclusive write");
    let output = isolated_inventory(&config);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).expect("stderr");
    let error: serde_json::Value =
        serde_json::from_str(stderr.lines().last().expect("error")).expect("json");
    assert_eq!(error["error_kind"], "database_locked");
    writer
        .execute_batch("COMMIT")
        .expect("still owns the transaction");
    assert_inventory_count(&config, 0);
    assert_healthy_index(&writer);
}

#[test]
fn cli_does_not_change_checkpointed_database_bytes() {
    for mode in ["WAL", "DELETE"] {
        let (_home, config) = make_test_config();
        let path = config.envelope_db_path();
        let writer = make_test_db(&path);
        writer
            .pragma_update(None, "journal_mode", mode)
            .expect("journal");
        drop(writer);
        // Compare only with all connections closed, never bypass SQLite locking.
        let before = std::fs::read(&path).expect("original");
        assert_inventory_count(&config, 1);
        assert!(before == std::fs::read(&path).expect("after read"));
    }
}

fn leave_interrupted_transaction() -> ! {
    // Create an isolated index from scratch, never open an existing Mail store.
    std::fs::create_dir("V10").expect("new test directory");
    std::fs::create_dir("V10/MailData").expect("data directory");
    let writer = make_test_db(std::path::Path::new("V10/MailData/Envelope Index"));
    writer
        .execute_batch(
            "PRAGMA journal_mode=DELETE;
         PRAGMA synchronous=FULL;
         PRAGMA cache_size=3;
         CREATE TABLE spill(data BLOB);
         BEGIN IMMEDIATE;
         UPDATE messages SET mailbox=2 WHERE ROWID=1;
         INSERT INTO spill VALUES(zeroblob(524288));",
        )
        .expect("spill uncommitted pages to disk");
    // Simulate process death before SQLite can roll back on close.
    std::process::exit(42);
}

#[test]
fn cli_leaves_crash_recovery_to_the_writer() {
    const CHILD: &str = "MAIL_TEST_NEW_INTERRUPTED_INDEX";
    if std::env::var_os(CHILD).is_some() {
        leave_interrupted_transaction();
    }
    let home = TempDir::new().expect("home");
    let child = Command::new(std::env::current_exe().expect("binary"))
        .args(["--exact", "cli_leaves_crash_recovery_to_the_writer"])
        .env_clear()
        .env(CHILD, "1")
        .current_dir(home.path())
        .output()
        .expect("simulate crash");
    assert_eq!(child.status.code(), Some(42), "{child:?}");
    let config = MailConfig::new(
        home.path().to_owned(),
        "V10".into(),
        None,
        Default::default(),
        None,
    )
    .expect("config");
    let db = config.envelope_db_path();
    let journal = db.with_file_name("Envelope Index-journal");
    let original_db = std::fs::read(&db).expect("db");
    let original_journal = std::fs::read(&journal).expect("hot journal");
    assert!(!isolated_inventory(&config).status.success());
    assert!(std::fs::read(&db).expect("db") == original_db);
    assert!(std::fs::read(journal).expect("hot journal") == original_journal);
    let writer = make_test_db(&db);
    assert_healthy_index(&writer);
    assert_inventory_count(&config, 1);
}

#[test]
fn truncated_emlx_header_preserves_metadata_without_a_restart_loop() {
    let (home, config) = make_test_config();
    let path = seed_emlx_in_account(&config, "account-a", "INBOX", 1, "");
    std::fs::write(path, "1\nMessage-ID: <msg1@mail>\n\nBody").expect("truncated");
    let output = cli()
        .env_clear()
        .env("HOME", home.path())
        .arg("--mail-directory")
        .arg(home.path())
        .args(["get-message", "--message-id", "1"])
        .output()
        .expect("read");
    assert!(output.status.success(), "{output:?}");
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).expect("result");
    assert_eq!(result["outcome"], "partial");
    assert_eq!(result["message"]["subject"], "Q3 Review");
    assert!(result["message"]["body"].is_null());
}

fn message_from_fixture(config: &MailConfig, flags: &[&str]) -> serde_json::Value {
    let output = cli()
        .env_clear()
        .env("HOME", &config.mail_directory)
        .arg("--mail-directory")
        .arg(&config.mail_directory)
        .args(["get-message", "--message-id", "1"])
        .args(flags)
        .output()
        .expect("read");
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).expect("message")
}

#[test]
fn unavailable_attachment_summary_keeps_the_body_and_continuation() {
    let (_home, config) = make_test_config();
    let mail = concat!(
        "Message-ID: <msg1@mail>\nContent-Type: multipart/mixed; boundary=b\n\n",
        "--b\nContent-Type: text/plain\n\nBody text\n",
        "--b\nContent-Type: text/plain\nContent-Disposition: attachment; filename=other.txt\n\n\n--b--\n"
    );
    seed_emlx_in_account(&config, "account-a", "INBOX", 1, mail);
    std::fs::write(
        config
            .mail_directory
            .join("V10/account-a/INBOX.mbox/Attachments"),
        "invalid",
    )
    .expect("blocked attachment directory");
    let first = message_from_fixture(&config, &["--limit", "4"]);
    assert_eq!(first["outcome"], "partial");
    assert_eq!(first["message"]["body"], "Body");
    assert_eq!(first["window"]["next_offset"], 4);
    let guidance = first["guidance"].as_str().expect("guidance");
    assert!(
        guidance.contains("offset=4") && guidance.contains("attachment"),
        "{guidance}"
    );
    let last = message_from_fixture(
        &config,
        &[
            "--offset",
            "4",
            "--source-revision",
            first["window"]["source_revision"]
                .as_str()
                .expect("revision"),
        ],
    );
    assert_eq!(last["outcome"], "partial");
    assert_eq!(last["message"]["body"], " text");
    assert_eq!(last["window"]["complete"], true);
    assert!(
        last["guidance"]
            .as_str()
            .expect("guidance")
            .contains("attachment")
    );
    let body = message_from_fixture(&config, &["--include-attachments-summary=false"]);
    assert_eq!(body["outcome"], "success");
    assert_eq!(body["message"]["body"], "Body text");
}

#[test]
fn continuation_cannot_silently_discard_body_parameters() {
    for flags in [
        vec!["--include-body=false", "--offset", "1"],
        vec!["--include-body=false", "--source-revision", "previous"],
    ] {
        let mut args = vec!["get-message", "--message-id", "1"];
        args.extend(flags);
        assert_failure(&args, 2, "usage_error");
    }
    assert_failure(
        &[
            "get-message",
            "--message-id",
            "2",
            "--source-revision",
            "previous",
        ],
        2,
        "usage_error",
    );
}

fn accounts_cli(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    cli()
        .env_clear()
        .env("HOME", home)
        .arg("--mail-directory")
        .arg(home)
        .args(args)
        .output()
        .expect("run CLI on fixture")
}

#[test]
fn unscoped_discovery_and_filters_share_account_names_and_addresses() {
    let (home, _, _) = seed_mail();
    seed_accounts_db(home.path());
    let run = |args: &[&str]| -> serde_json::Value {
        let output = accounts_cli(home.path(), args);
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice(&output.stdout).expect("result")
    };
    let list = run(&["list-accounts"]);
    let personal = list["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .find(|a| a["account_id"] == "imap://account-a")
        .expect("personal");
    assert_eq!(personal["account_name"], "Personal Gmail");
    assert_eq!(personal["email"], "personal@example.com");
    for account in ["Personal Gmail", "personal@example.com", "imap://account-a"] {
        let results = run(&["search", "--account", account]);
        assert_eq!(results["messages"][0]["id"], "1");
    }
}

#[test]
fn unreadable_accounts_metadata_does_not_weaken_scope_or_break_canonical_filters() {
    let (home, _, _) = seed_mail();
    seed_accounts_db(home.path());
    std::fs::write(
        home.path().join("Library/Accounts/Accounts4.sqlite"),
        b"invalid",
    )
    .expect("corrupt fixture");
    for args in [
        vec!["list-accounts"],
        vec!["search", "--account", "imap://account-a"],
    ] {
        let output = accounts_cli(home.path(), &args);
        assert!(output.status.success(), "{output:?}");
    }
    for args in [
        vec!["--scope-account", "Personal Gmail", "list-accounts"],
        vec!["search", "--account", "Personal Gmail"],
    ] {
        let output = accounts_cli(home.path(), &args);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
}

// Exercise startup in a child with isolated HOME, independent of the developer's Scope.
#[test]
fn build_config_uses_cli_mail_directory() {
    let (home, _, _) = seed_mail();
    let output = cli()
        .env_clear()
        .env("HOME", home.path())
        .env("APPLE_MAIL_DIR", home.path().join("missing"))
        .arg("--mail-directory")
        .arg(home.path())
        .arg("list-accounts")
        .output()
        .expect("CLI");
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn build_config_uses_cli_mail_version() {
    let (home, _, _) = seed_mail();
    std::fs::rename(home.path().join("V10"), home.path().join("V8")).expect("nondefault version");
    let output = accounts_cli(home.path(), &["--mail-version", "V8", "list-accounts"]);
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn build_config_works_with_directory_only() {
    let (home, _, _) = seed_mail();
    let output = accounts_cli(home.path(), &["list-accounts"]);
    let list: serde_json::Value = serde_json::from_slice(&output.stdout).expect("accounts");
    assert_eq!(list["accounts"].as_array().expect("all accounts").len(), 2);
}

#[test]
fn build_config_fails_on_empty_mail_version() {
    let (home, _, _) = seed_mail();
    let output = accounts_cli(home.path(), &["--mail-version", "", "list-accounts"]);
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).expect("error");
    assert_eq!(error["error_kind"], "config_error");
}

#[cfg(unix)]
#[test]
fn mail_layout_does_not_follow_redirected_index_directories() {
    for subdir in ["V10", "V10/MailData"] {
        let (home, config) = make_test_config();
        let original = home.path().join(subdir);
        let other = home.path().join("other");
        std::fs::rename(&original, &other).expect("move directory");
        std::os::unix::fs::symlink(&other, &original).expect("link directory");
        let output = isolated_inventory(&config);
        assert_eq!(output.status.code(), Some(5), "{subdir}: {output:?}");
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("config_error"));
    }
}

#[cfg(unix)]
#[test]
fn scoped_message_ignores_hard_link_to_another_account() {
    let (home, config) = make_test_config();
    seed_accounts_db(home.path());
    make_test_db(&config.envelope_db_path())
        .execute("UPDATE messages SET summary=NULL WHERE ROWID=1", [])
        .expect("force preview from EMLX");
    let email = "Message-ID: <msg1@mail>\nContent-Type: text/plain\n\nOTHER ACCOUNT";
    let original = seed_emlx_in_account(&config, "account-b", "INBOX", 1, email);
    let alias = seed_emlx_in_account(&config, "account-a", "INBOX", 1, "");
    std::fs::remove_file(&alias).expect("remove placeholder");
    std::fs::hard_link(original, &alias).expect("link");
    let run = |cmd: &[&str]| {
        let mut args = vec!["--scope-account", "Personal Gmail"];
        args.extend_from_slice(cmd);
        let output = accounts_cli(home.path(), &args);
        assert!(output.status.success(), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("OTHER ACCOUNT"));
        serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("result")
    };
    let message = run(&["get-message", "--message-id", "1"]);
    assert_eq!(message["outcome"], "partial");
    assert!(message["message"]["body"].is_null());
    let preview = run(&[
        "search",
        "--subject-query",
        "Review",
        "--include-body-preview",
    ]);
    assert_eq!(preview["messages"][0]["id"], "1");
    assert!(preview["messages"][0]["body_preview"].is_null());
}

fn identical_attachment_fixture() -> TempDir {
    let (home, config) = make_test_config();
    let mut email = String::from(
        "Message-ID: <msg1@mail>\nContent-Type: multipart/mixed; boundary=b\n\n--b\nContent-Type: text/plain\n\nBody\n",
    );
    for (n, mime) in [
        "text/plain",
        "text/html",
        "text/plain",
        "application/octet-stream",
    ]
    .iter()
    .enumerate()
    {
        email.push_str(&format!("--b\nContent-Type: {mime}\nContent-Disposition: attachment; filename=item{n}.txt\n\n<b>same content</b>\n"));
    }
    email.push_str("--b--\n");
    seed_emlx_in_account(&config, "account-a", "INBOX", 1, &email);
    home
}

fn read_fixture_attachment(home: &TempDir, id: &str, extra: &[&str]) -> std::process::Output {
    let mut args = vec!["get-attachment", "--message-id", "1", "--attachment-id", id];
    args.extend_from_slice(extra);
    accounts_cli(home.path(), &args)
}

#[test]
fn continuation_cannot_cross_between_attachments_with_identical_bytes() {
    let home = identical_attachment_fixture();
    let first = read_fixture_attachment(&home, "1:0", &["--limit", "3"]);
    let page: serde_json::Value = serde_json::from_slice(&first.stdout).expect("first");
    assert_eq!(page["window"]["next_offset"], 3);
    let revision = page["window"]["source_revision"]
        .as_str()
        .expect("revision");
    let flags = ["--offset", "3", "--source-revision", revision];
    let resumed = read_fixture_attachment(&home, "1:0", &flags);
    assert!(resumed.status.success(), "{resumed:?}");
    for other in ["1:1", "1:2"] {
        let result = read_fixture_attachment(&home, other, &flags);
        assert_eq!(result.status.code(), Some(2), "{result:?}");
        assert!(result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("revision mismatch"));
    }
}

#[test]
fn unavailable_extraction_has_no_valid_nonzero_offset() {
    let home = identical_attachment_fixture();
    let first = read_fixture_attachment(&home, "1:3", &[]);
    let value: serde_json::Value = serde_json::from_slice(&first.stdout).expect("first");
    assert_eq!(value["outcome"], "partial");
    assert!(value["window"].is_null());
    let result = read_fixture_attachment(&home, "1:3", &["--offset", "1"]);
    assert_eq!(result.status.code(), Some(2), "{result:?}");
    assert!(result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("offset 0"));
}

#[test]
fn ambiguous_account_records_block_scope_but_preserve_unscoped_id_search() {
    let (home, directory, version) = seed_mail();
    seed_accounts_db(home.path());
    let writer = rusqlite::Connection::open(home.path().join("Library/Accounts/Accounts4.sqlite"))
        .expect("writer");
    writer
        .execute(
            "INSERT INTO ZACCOUNT VALUES (3,'Other','other@example.com','account-a',1)",
            [],
        )
        .expect("duplicate");
    let run = |args: &[&str]| {
        cli()
            .env_clear()
            .env("HOME", home.path())
            .args(["--mail-directory", &directory, "--mail-version", &version])
            .args(args)
            .output()
            .expect("run cli")
    };
    let scoped = run(&["--scope-account", "Other", "list-accounts"]);
    assert_eq!(scoped.status.code(), Some(5));
    assert!(scoped.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&scoped.stderr).contains("other@example.com"));

    let page = run(&["search", "--account", "imap://account-a"]);
    assert!(page.status.success(), "{page:?}");
    let result: serde_json::Value = serde_json::from_slice(&page.stdout).expect("search page");
    assert_eq!(result["messages"][0]["id"], "1");
}
