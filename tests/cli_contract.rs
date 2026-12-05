//! Process-level tests for the CLI contract outside the skills command.
//!
//! These cover the data commands, so a change to the dispatch order in
//! `runner.rs` cannot silently break them.

mod support;

use std::process::Command;

use support::{make_test_config, seed_emlx_in_account};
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
fn list_accounts_prints_json_on_stdout_and_exits_zero() {
    let (_temp_dir, mail_directory, mail_version) = seed_mail();
    let output = cli()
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
    let output = cli()
        .args(["--mail-directory", "/nonexistent/mail/dir", "list-accounts"])
        .output()
        .expect("run cli");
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
