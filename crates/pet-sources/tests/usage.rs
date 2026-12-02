//! Usage provider behaviour against synthetic records in temporary
//! directories. Nothing here reads or writes the real `~/.claude` or
//! `~/.codex`; the fixtures are hand-written.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use pet_core::TokenUsage;
use pet_sources::{
    ClaudeCodeProvider, CodexProvider, ProviderStatus, ScanReport, UsageProvider,
    system_usage_providers,
};
use serde_json::json;
use tempfile::TempDir;

const CLAUDE_SESSION_A: &str = include_str!("fixtures/claude/session_a.jsonl");
const CLAUDE_SESSION_B: &str = include_str!("fixtures/claude/session_b.jsonl");
const CLAUDE_APPENDED: &str = include_str!("fixtures/claude/appended.jsonl");
const CLAUDE_ODD_LINES: &str = include_str!("fixtures/claude/odd_lines.jsonl");
const CLAUDE_MALFORMED: &str = include_str!("fixtures/claude/malformed.jsonl");
const CODEX_ROLLOUT_A: &str = include_str!("fixtures/codex/rollout_a.jsonl");
const CODEX_APPENDED: &str = include_str!("fixtures/codex/appended.jsonl");
const CODEX_ROLLOUT_B: &str = include_str!("fixtures/codex/rollout_b.jsonl");
const CODEX_MALFORMED: &str = include_str!("fixtures/codex/malformed.jsonl");

fn usage(input: u64, output: u64, cache_write: u64, cache_read: u64) -> TokenUsage {
    TokenUsage {
        input,
        output,
        cache_write,
        cache_read,
    }
}

const NONE: TokenUsage = TokenUsage {
    input: 0,
    output: 0,
    cache_write: 0,
    cache_read: 0,
};

/// What `CLAUDE_SESSION_A` is worth once duplicates and the streaming
/// placeholder are resolved.
const SESSION_A_TOTAL: TokenUsage = TokenUsage {
    input: 30,
    output: 45,
    cache_write: 100,
    cache_read: 1050,
};

/// Cursor state of a provider that already did its first scan of `dir`, so
/// existing files are read from their start.
fn initialized_state(dir: &Path) -> serde_json::Value {
    json!({
        "initialized": true,
        "root": fs::canonicalize(dir).unwrap().to_string_lossy(),
    })
}

fn set_age(path: &Path, age: Duration) {
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - age).unwrap();
}

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn append(path: &Path, content: &str) {
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(content.as_bytes()).unwrap();
}

/// A record line for `request` with the given counts.
fn claude_line(request: &str, input: u64, output: u64) -> String {
    format!(
        "{{\"type\":\"assistant\",\"requestId\":\"{request}\",\"message\":{{\"id\":\"msg_{request}\",\"usage\":{{\"input_tokens\":{input},\"output_tokens\":{output},\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0}}}}}}\n"
    )
}

struct Claude {
    dir: TempDir,
    provider: ClaudeCodeProvider,
}

impl Claude {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let provider = ClaudeCodeProvider::new(Some(dir.path().to_path_buf()));
        Self { dir, provider }
    }

    /// A provider that has already done its first scan, so existing files are
    /// read from their start.
    fn reading_everything() -> Self {
        let mut claude = Self::new();
        claude
            .provider
            .restore_cursors(&initialized_state(claude.dir.path()))
            .unwrap();
        claude
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join("projects").join(relative)
    }

    fn scan(&mut self) -> ScanReport {
        self.provider.scan()
    }
}

struct Codex {
    dir: TempDir,
    provider: CodexProvider,
}

impl Codex {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let provider = CodexProvider::new(Some(dir.path().to_path_buf()));
        Self { dir, provider }
    }

    fn reading_everything() -> Self {
        let mut codex = Self::new();
        codex
            .provider
            .restore_cursors(&initialized_state(codex.dir.path()))
            .unwrap();
        codex
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join("sessions").join(relative)
    }

    fn scan(&mut self) -> ScanReport {
        self.provider.scan()
    }
}

// ---------------------------------------------------------------- Claude Code

#[test]
fn claude_first_scan_counts_no_history_then_new_lines_once() {
    let mut claude = Claude::new();
    let file = claude.path("p1/a.jsonl");
    write(&file, CLAUDE_SESSION_A);

    let first = claude.scan();
    assert_eq!(first.usage, NONE);
    assert_eq!(first.status, ProviderStatus::Ok);

    append(&file, CLAUDE_APPENDED);
    let second = claude.scan();
    assert_eq!(second.usage, usage(4, 6, 8, 10));
    assert_eq!(second.status, ProviderStatus::Ok);

    // Same scan again with nothing new.
    let third = claude.scan();
    assert_eq!(third.usage, NONE);
    assert_eq!(third.files_read, 0);
    assert!(!third.cursors_changed);
}

#[test]
fn claude_file_created_after_first_scan_is_counted_from_its_start() {
    let mut claude = Claude::new();
    write(&claude.path("p1/a.jsonl"), CLAUDE_SESSION_A);
    assert_eq!(claude.scan().usage, NONE);

    // A brand-new session, and a sub-agent transcript of an existing one.
    write(&claude.path("p1/b.jsonl"), CLAUDE_SESSION_B);
    write(
        &claude.path("p1/a/subagents/agent-1.jsonl"),
        &claude_line("req_sub", 2, 2),
    );
    let report = claude.scan();
    assert_eq!(report.usage, usage(9, 5, 0, 0));

    assert_eq!(
        claude.scan().usage,
        NONE,
        "second identical scan counts nothing"
    );
}

#[test]
fn claude_duplicate_lines_and_streaming_placeholder_count_once() {
    let mut claude = Claude::reading_everything();
    write(&claude.path("p1/a.jsonl"), CLAUDE_SESSION_A);

    assert_eq!(claude.scan().usage, SESSION_A_TOTAL);
    assert_eq!(claude.scan().usage, NONE);
}

#[test]
fn claude_request_repeated_in_a_later_scan_is_not_counted_again() {
    let mut claude = Claude::new();
    let file = claude.path("p1/a.jsonl");
    // History ends with a request that is still streaming (placeholder counts).
    write(&file, &claude_line("req_x", 1, 1));
    assert_eq!(claude.scan().usage, NONE);

    // Its repeat with the final counts only credits the growth.
    append(&file, &claude_line("req_x", 20, 40));
    assert_eq!(claude.scan().usage, usage(19, 39, 0, 0));

    // And a verbatim repeat credits nothing.
    append(&file, &claude_line("req_x", 20, 40));
    assert_eq!(claude.scan().usage, NONE);
}

#[test]
fn claude_dedup_window_survives_a_baseline_over_a_large_file() {
    // More than the 1 MiB baseline window of history.
    let mut history = String::new();
    for index in 0..8000 {
        history.push_str(&claude_line(&format!("req_{index:05}"), 3, 4));
    }
    assert!(history.len() > 1024 * 1024);

    let mut claude = Claude::new();
    let file = claude.path("p1/big.jsonl");
    write(&file, &history);
    assert_eq!(claude.scan().usage, NONE);

    // A repeat of the last request of the history, and one new request.
    append(&file, &claude_line("req_07999", 3, 4));
    append(&file, &claude_line("req_new", 5, 6));
    assert_eq!(claude.scan().usage, usage(5, 6, 0, 0));
}

#[test]
fn claude_partial_line_waits_for_the_next_scan() {
    let mut claude = Claude::reading_everything();
    let file = claude.path("p1/a.jsonl");
    let line = claude_line("req_p", 11, 22);
    let body = line.trim_end();
    let (head, tail) = body.split_at(body.len() / 2);

    write(&file, head);
    let first = claude.scan();
    assert_eq!(first.usage, NONE);
    assert_eq!(
        first.status,
        ProviderStatus::Ok,
        "a half line is not an error"
    );

    // The rest of the text arrives, but the newline has not: still waiting.
    append(&file, tail);
    assert_eq!(claude.scan().usage, NONE);

    append(
        &file, "
",
    );
    assert_eq!(claude.scan().usage, usage(11, 22, 0, 0));
    assert_eq!(claude.scan().usage, NONE);
}

#[test]
fn claude_partial_line_at_first_scan_is_counted_when_it_completes() {
    let mut claude = Claude::new();
    let file = claude.path("p1/a.jsonl");
    let line = claude_line("req_p", 11, 22);
    let (head, tail) = line.split_at(line.len() / 2);

    write(&file, &format!("{}{head}", claude_line("req_old", 1, 1)));
    assert_eq!(claude.scan().usage, NONE);

    append(&file, tail);
    assert_eq!(claude.scan().usage, usage(11, 22, 0, 0));
}

#[test]
fn claude_crlf_line_endings_are_read() {
    let mut claude = Claude::reading_everything();
    let content = claude_line("req_a", 1, 2).replace('\n', "\r\n")
        + &claude_line("req_b", 3, 4).replace('\n', "\r\n");
    write(&claude.path("p1/a.jsonl"), &content);
    let report = claude.scan();
    assert_eq!(report.usage, usage(4, 6, 0, 0));
    assert_eq!(report.status, ProviderStatus::Ok);
}

#[test]
fn claude_empty_usage_and_unrelated_lines_are_ignored() {
    let mut claude = Claude::reading_everything();
    write(&claude.path("p1/a.jsonl"), CLAUDE_ODD_LINES);
    let report = claude.scan();
    assert_eq!(report.usage, NONE);
    assert_eq!(report.status, ProviderStatus::Ok);
    assert_eq!(report.skipped_records, 0);
}

#[test]
fn claude_truncated_file_is_reread_without_recounting() {
    let mut claude = Claude::reading_everything();
    let file = claude.path("p1/a.jsonl");
    write(&file, CLAUDE_SESSION_A);
    assert_eq!(claude.scan().usage, SESSION_A_TOTAL);

    // Rewritten shorter than the old offset: only the first two lines remain.
    let shorter: String = CLAUDE_SESSION_A
        .lines()
        .take(2)
        .map(|l| format!("{l}\n"))
        .collect();
    write(&file, &shorter);
    let report = claude.scan();
    assert_eq!(
        report.usage, NONE,
        "already-credited requests are not credited again"
    );
    assert_eq!(report.status, ProviderStatus::Ok);

    // And it keeps working afterwards.
    append(&file, CLAUDE_APPENDED);
    assert_eq!(claude.scan().usage, usage(4, 6, 8, 10));
}

#[test]
fn claude_replaced_file_that_grew_is_detected_by_its_prefix() {
    let mut claude = Claude::reading_everything();
    let file = claude.path("p1/a.jsonl");
    write(&file, CLAUDE_SESSION_B);
    assert_eq!(claude.scan().usage, usage(7, 3, 0, 0));

    // Replaced by a larger file that starts differently and happens to
    // contain the old request too.
    write(&file, &format!("{CLAUDE_SESSION_A}{CLAUDE_SESSION_B}"));
    assert_eq!(claude.scan().usage, SESSION_A_TOTAL);
}

#[test]
fn claude_excluded_file_names_are_not_read() {
    let mut claude = Claude::reading_everything();
    let line = claude_line("req_e", 5, 5);
    write(&claude.path("p1/live.jsonl"), &line);
    write(
        &claude.path("p1/live.orphaned-1700000000-abcd.jsonl"),
        &claude_line("req_o", 100, 100),
    );
    write(
        &claude.path("p1/live.jsonl.superseded-1700000000"),
        &claude_line("req_s", 100, 100),
    );
    write(
        &claude.path("p1/notes.txt"),
        &claude_line("req_t", 100, 100),
    );

    assert_eq!(claude.scan().usage, usage(5, 5, 0, 0));
}

#[test]
fn claude_malformed_records_degrade_the_status_but_the_rest_is_counted() {
    let mut claude = Claude::reading_everything();
    let file = claude.path("p1/a.jsonl");
    write(&file, CLAUDE_MALFORMED);

    let report = claude.scan();
    assert_eq!(report.usage, usage(2, 3, 4, 5));
    assert_eq!(report.skipped_records, 3);
    match &report.status {
        ProviderStatus::Degraded(message) => {
            assert!(message.contains("3 unreadable record(s)"), "{message}");
            assert!(
                !message.contains("many"),
                "status must not echo record content"
            );
        }
        other => panic!("expected Degraded, got {other:?}"),
    }

    // The bad lines are behind the cursor now: the next scan is clean.
    let next = claude.scan();
    assert_eq!(next.status, ProviderStatus::Ok);
    assert_eq!(next.skipped_records, 0);
}

#[test]
fn claude_root_that_appears_later_has_its_history_taken_as_baseline() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("not-there");
    let mut provider = ClaudeCodeProvider::new(Some(root.clone()));
    let report = provider.scan();
    assert!(matches!(report.status, ProviderStatus::Unavailable(_)));
    assert_eq!(report.usage, NONE);
    // Nothing was baselined, so there is nothing for the host to persist.
    assert!(!report.cursors_changed);
    assert_eq!(provider.export_cursors()["initialized"], json!(false));

    // The tool (or the environment variable that points at it) shows up later
    // with a month of history: that history is not credited.
    let file = root.join("projects").join("p1").join("a.jsonl");
    write(&file, CLAUDE_SESSION_A);
    let report = provider.scan();
    assert_eq!(report.status, ProviderStatus::Ok);
    assert_eq!(report.usage, NONE);

    // From then on it behaves as usual.
    append(&file, CLAUDE_APPENDED);
    assert_eq!(provider.scan().usage, usage(4, 6, 8, 10));
    write(
        &root.join("projects").join("p1").join("b.jsonl"),
        CLAUDE_SESSION_B,
    );
    assert_eq!(provider.scan().usage, usage(7, 3, 0, 0));
}

#[test]
fn claude_same_directory_spelled_differently_is_not_a_new_root() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("projects/p1/a.jsonl");
    write(&file, CLAUDE_SESSION_A);

    let mut first = ClaudeCodeProvider::new(Some(dir.path().to_path_buf()));
    assert_eq!(first.scan().usage, NONE);
    let saved = first.export_cursors();

    // Same directory, reached through a detour and a trailing separator.
    let mut respelled = dir.path().join("projects").join("..");
    respelled.push("");
    let mut second = ClaudeCodeProvider::new(Some(respelled));
    second.restore_cursors(&saved).unwrap();
    let report = second.scan();
    assert_eq!(report.usage, NONE, "the existing history is not credited");
    assert!(!report.cursors_changed, "the saved cursors still apply");

    append(&file, CLAUDE_APPENDED);
    assert_eq!(second.scan().usage, usage(4, 6, 8, 10));
}

#[test]
fn claude_different_root_starts_a_new_baseline() {
    let old_root = TempDir::new().unwrap();
    let new_root = TempDir::new().unwrap();
    write(
        &old_root.path().join("projects/p1/a.jsonl"),
        CLAUDE_SESSION_A,
    );
    let new_file = new_root.path().join("projects/p1/other.jsonl");
    write(&new_file, CLAUDE_SESSION_A);

    let mut before = ClaudeCodeProvider::new(Some(old_root.path().to_path_buf()));
    before.scan();
    let saved = before.export_cursors();

    // Same host state, but the provider now points at another config dir
    // (for instance `CLAUDE_CONFIG_DIR` changed between runs).
    let mut after = ClaudeCodeProvider::new(Some(new_root.path().to_path_buf()));
    after.restore_cursors(&saved).unwrap();
    let report = after.scan();
    assert_eq!(
        report.usage, NONE,
        "the other directory's history is not credited"
    );
    assert!(report.cursors_changed);

    append(&new_file, CLAUDE_APPENDED);
    assert_eq!(after.scan().usage, usage(4, 6, 8, 10));
}

#[test]
fn claude_unknown_directory_is_unavailable() {
    let mut provider = ClaudeCodeProvider::new(None);
    assert!(matches!(
        provider.scan().status,
        ProviderStatus::Unavailable(_)
    ));
}

#[test]
fn claude_cursors_survive_a_restart_and_nothing_is_counted_twice() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("projects/p1/a.jsonl");
    write(&file, CLAUDE_SESSION_A);

    let mut first = ClaudeCodeProvider::new(Some(dir.path().to_path_buf()));
    assert_eq!(first.scan().usage, NONE);
    append(&file, &claude_line("req_1", 1, 1));
    append(&file, &claude_line("req_before_exit", 2, 2));
    let counted = first.scan();
    assert_eq!(counted.usage, usage(3, 3, 0, 0));
    assert!(counted.cursors_changed);
    let saved = first.export_cursors();
    let saved_text = saved.to_string();
    assert!(
        !saved_text.contains("synthetic"),
        "cursors hold no record content"
    );

    // Written while the app was closed.
    append(&file, &claude_line("req_while_closed", 5, 5));

    let mut second = ClaudeCodeProvider::new(Some(dir.path().to_path_buf()));
    second.restore_cursors(&saved).unwrap();
    assert_eq!(second.scan().usage, usage(5, 5, 0, 0));
    assert_eq!(second.scan().usage, NONE);
}

#[test]
fn claude_unreadable_cursor_state_is_reported_and_ignored() {
    let dir = TempDir::new().unwrap();
    write(&dir.path().join("projects/p1/a.jsonl"), CLAUDE_SESSION_A);
    let mut provider = ClaudeCodeProvider::new(Some(dir.path().to_path_buf()));

    assert!(provider.restore_cursors(&json!({"files": 5})).is_err());
    // Fresh state: the next scan is a first scan, so no history is counted.
    assert_eq!(provider.scan().usage, NONE);
    // A missing entry in `cursors.json` is not an error.
    assert!(provider.restore_cursors(&serde_json::Value::Null).is_ok());
}

#[test]
fn claude_deleted_files_drop_their_cursor() {
    let mut claude = Claude::new();
    let file = claude.path("p1/a.jsonl");
    write(&file, CLAUDE_SESSION_A);
    claude.scan();
    let with_file = claude.provider.export_cursors();
    assert_eq!(with_file["files"].as_object().unwrap().len(), 1);

    fs::remove_file(&file).unwrap();
    let report = claude.scan();
    assert!(report.cursors_changed);
    assert!(
        claude.provider.export_cursors()["files"]
            .as_object()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn claude_oversized_line_is_skipped_without_stopping_the_scan() {
    let mut claude = Claude::reading_everything();
    // Bigger than the 16 MiB per-line limit.
    let huge = format!(
        "{{\"type\":\"user\",\"message\":{{\"content\":\"{}\"}}}}\n",
        "x".repeat(17 * 1024 * 1024)
    );
    let content = format!(
        "{}{huge}{}",
        claude_line("req_a", 1, 1),
        claude_line("req_b", 2, 2)
    );
    write(&claude.path("p1/a.jsonl"), &content);

    let report = claude.scan();
    assert_eq!(report.usage, usage(3, 3, 0, 0));
    assert_eq!(report.skipped_records, 1);
    assert!(matches!(report.status, ProviderStatus::Degraded(_)));
}

// ---------------------------------------------------------------------- Codex

#[test]
fn codex_first_scan_counts_no_history_then_only_the_growth() {
    let mut codex = Codex::new();
    let file = codex.path("2026/01/01/rollout-2026-01-01T00-00-00-aaa.jsonl");
    write(&file, CODEX_ROLLOUT_A);

    assert_eq!(codex.scan().usage, NONE);

    // Total goes 3000 -> 3500: input (cached excluded) +200, output +30,
    // cache read +300. Not the whole running total.
    append(&file, CODEX_APPENDED);
    assert_eq!(codex.scan().usage, usage(200, 30, 0, 300));
    assert_eq!(codex.scan().usage, NONE);
}

#[test]
fn codex_new_session_after_first_scan_is_counted_from_its_start() {
    let mut codex = Codex::new();
    write(
        &codex.path("2026/01/01/rollout-2026-01-01T00-00-00-aaa.jsonl"),
        CODEX_ROLLOUT_A,
    );
    assert_eq!(codex.scan().usage, NONE);

    write(
        &codex.path("2026/01/02/rollout-2026-01-02T00-00-00-bbb.jsonl"),
        CODEX_ROLLOUT_B,
    );
    assert_eq!(codex.scan().usage, usage(200, 10, 0, 0));
    assert_eq!(codex.scan().usage, NONE);
}

#[test]
fn codex_repeated_totals_and_null_info_count_once() {
    let mut codex = Codex::reading_everything();
    write(
        &codex.path("2026/01/01/rollout-2026-01-01T00-00-00-aaa.jsonl"),
        CODEX_ROLLOUT_A,
    );
    // Final running total: input 3000 (2400 cached), output 120.
    let report = codex.scan();
    assert_eq!(report.usage, usage(600, 120, 0, 2400));
    assert_eq!(report.status, ProviderStatus::Ok);
    assert_eq!(codex.scan().usage, NONE);
}

#[test]
fn codex_baseline_widens_until_it_finds_a_running_total() {
    // The only token_count sits at the start; more than the 1 MiB baseline
    // window of other records follows.
    let mut content = String::new();
    content.push_str(CODEX_ROLLOUT_B);
    let filler = "{\"type\":\"response_item\",\"payload\":{\"type\":\"synthetic\"}}\n";
    while content.len() < 2 * 1024 * 1024 {
        content.push_str(filler);
    }

    let mut codex = Codex::new();
    let file = codex.path("2026/01/02/rollout-2026-01-02T00-00-00-bbb.jsonl");
    write(&file, &content);
    assert_eq!(codex.scan().usage, NONE);

    // Total goes from 200 to 230 input: only +30 is new, not the whole 230.
    append(
        &file,
        "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":230,\"cached_input_tokens\":0,\"output_tokens\":15}}}}\n",
    );
    assert_eq!(codex.scan().usage, usage(30, 5, 0, 0));
}

#[test]
fn codex_truncated_file_is_reread_without_recounting() {
    let mut codex = Codex::reading_everything();
    let file = codex.path("2026/01/01/rollout-2026-01-01T00-00-00-aaa.jsonl");
    write(&file, CODEX_ROLLOUT_A);
    assert_eq!(codex.scan().usage, usage(600, 120, 0, 2400));

    let shorter: String = CODEX_ROLLOUT_A
        .lines()
        .take(4)
        .map(|l| format!("{l}\n"))
        .collect();
    write(&file, &shorter);
    assert_eq!(codex.scan().usage, NONE);

    // Growth beyond what was credited before still counts.
    append(&file, CODEX_APPENDED);
    assert_eq!(codex.scan().usage, usage(200, 30, 0, 300));
}

#[test]
fn codex_partial_line_waits_for_the_next_scan() {
    let mut codex = Codex::reading_everything();
    let file = codex.path("2026/01/02/rollout-2026-01-02T00-00-00-bbb.jsonl");
    let (head, tail) = CODEX_ROLLOUT_B.split_at(CODEX_ROLLOUT_B.len() - 40);
    write(&file, head);
    assert_eq!(codex.scan().usage, NONE);
    append(&file, tail);
    assert_eq!(codex.scan().usage, usage(200, 10, 0, 0));
}

#[test]
fn codex_archived_sessions_and_other_files_are_not_read() {
    let mut codex = Codex::reading_everything();
    write(
        &codex.path("2026/01/02/rollout-2026-01-02T00-00-00-bbb.jsonl"),
        CODEX_ROLLOUT_B,
    );
    write(&codex.path("2026/01/02/notes.jsonl"), CODEX_ROLLOUT_A);
    write(&codex.path("history.jsonl"), CODEX_ROLLOUT_A);
    write(
        &codex.dir.path().join("archived_sessions/rollout-old.jsonl"),
        CODEX_ROLLOUT_A,
    );
    assert_eq!(codex.scan().usage, usage(200, 10, 0, 0));
}

#[test]
fn codex_malformed_records_degrade_the_status_but_the_rest_is_counted() {
    let mut codex = Codex::reading_everything();
    write(
        &codex.path("2026/01/03/rollout-2026-01-03T00-00-00-ccc.jsonl"),
        CODEX_MALFORMED,
    );
    let report = codex.scan();
    assert_eq!(report.usage, usage(30, 6, 0, 10));
    assert_eq!(report.skipped_records, 1);
    assert!(matches!(report.status, ProviderStatus::Degraded(_)));
    assert_eq!(codex.scan().status, ProviderStatus::Ok);
}

#[test]
fn codex_missing_directory_is_unavailable() {
    let dir = TempDir::new().unwrap();
    let mut provider = CodexProvider::new(Some(dir.path().join("none")));
    let report = provider.scan();
    assert!(matches!(report.status, ProviderStatus::Unavailable(_)));
    assert_eq!(report.usage, NONE);
}

#[test]
fn codex_cursors_survive_a_restart() {
    let dir = TempDir::new().unwrap();
    let file = dir
        .path()
        .join("sessions/2026/01/01/rollout-2026-01-01T00-00-00-aaa.jsonl");
    write(&file, CODEX_ROLLOUT_A);

    let mut first = CodexProvider::new(Some(dir.path().to_path_buf()));
    assert_eq!(first.scan().usage, NONE);
    let saved = first.export_cursors();

    append(&file, CODEX_APPENDED);
    let mut second = CodexProvider::new(Some(dir.path().to_path_buf()));
    second.restore_cursors(&saved).unwrap();
    assert_eq!(second.scan().usage, usage(200, 30, 0, 300));
}

#[test]
fn codex_root_that_appears_later_or_changes_has_its_history_taken_as_baseline() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home-a");
    let mut provider = CodexProvider::new(Some(home.clone()));
    assert!(matches!(
        provider.scan().status,
        ProviderStatus::Unavailable(_)
    ));
    assert_eq!(provider.export_cursors()["initialized"], json!(false));

    let file = home.join("sessions/2026/01/01/rollout-2026-01-01T00-00-00-aaa.jsonl");
    write(&file, CODEX_ROLLOUT_A);
    assert_eq!(provider.scan().usage, NONE);
    append(&file, CODEX_APPENDED);
    assert_eq!(provider.scan().usage, usage(200, 30, 0, 300));
    let saved = provider.export_cursors();

    // Another home with its own history: a new baseline.
    let other = dir.path().join("home-b");
    write(
        &other.join("sessions/2026/01/02/rollout-2026-01-02T00-00-00-bbb.jsonl"),
        CODEX_ROLLOUT_B,
    );
    let mut moved = CodexProvider::new(Some(other));
    moved.restore_cursors(&saved).unwrap();
    assert_eq!(moved.scan().usage, NONE);

    // The first home spelled differently keeps its cursors.
    let mut respelled = CodexProvider::new(Some(home.join("sessions").join("..")));
    respelled.restore_cursors(&saved).unwrap();
    let report = respelled.scan();
    assert_eq!(report.usage, NONE);
    assert!(!report.cursors_changed);
}

// ------------------------------------------------------------ Cursor state size

fn payload_len(state: &serde_json::Value, file_name: &str) -> usize {
    let files = state["files"].as_object().unwrap();
    let (_, cursor) = files
        .iter()
        .find(|(path, _)| path.ends_with(file_name))
        .unwrap();
    cursor["payload"].as_array().unwrap().len()
}

#[test]
fn claude_dedup_keys_of_long_idle_files_are_not_kept() {
    let mut claude = Claude::new();
    let idle = claude.path("p1/idle.jsonl");
    let active = claude.path("p1/active.jsonl");
    write(&idle, CLAUDE_SESSION_A);
    write(&active, CLAUDE_SESSION_A);
    set_age(&idle, Duration::from_secs(3 * 24 * 60 * 60));

    claude.scan();
    let state = claude.provider.export_cursors();
    assert_eq!(
        payload_len(&state, "idle.jsonl"),
        0,
        "idle file keeps no keys"
    );
    assert_eq!(
        payload_len(&state, "active.jsonl"),
        2,
        "recent file keeps its keys"
    );

    // The idle file still works: a new request after the gap is counted once.
    append(&idle, &claude_line("req_after_gap", 8, 9));
    assert_eq!(claude.scan().usage, usage(8, 9, 0, 0));
    assert_eq!(claude.scan().usage, NONE);
}

#[test]
fn claude_dedup_state_stays_small_for_a_long_file() {
    let mut claude = Claude::reading_everything();
    let mut content = String::new();
    for index in 0..5000 {
        content.push_str(&claude_line(&format!("req_{index:05}"), 1, 1));
    }
    write(&claude.path("p1/long.jsonl"), &content);
    assert_eq!(claude.scan().usage, usage(5000, 5000, 0, 0));
    let state = claude.provider.export_cursors();
    assert!(payload_len(&state, "long.jsonl") <= 1024);
}

// ------------------------------------------------------ Lines that are not ours

#[test]
fn claude_non_assistant_line_mentioning_usage_is_ignored_whatever_its_shape() {
    let mut claude = Claude::reading_everything();
    let content = concat!(
        "{\"type\":\"system\",\"message\":\"plain string\",\"usage\":\"n/a\"}\n",
        "{\"type\":\"summary\",\"message\":[1,2],\"usage\":{\"input_tokens\":5}}\n",
    );
    write(&claude.path("p1/a.jsonl"), content);
    let report = claude.scan();
    assert_eq!(report.usage, NONE);
    assert_eq!(report.skipped_records, 0);
    assert_eq!(report.status, ProviderStatus::Ok);
}

#[test]
fn claude_assistant_line_with_a_broken_message_is_still_reported() {
    let mut claude = Claude::reading_everything();
    write(
        &claude.path("p1/a.jsonl"),
        "{\"type\":\"assistant\",\"requestId\":\"r\",\"message\":\"text\",\"usage\":1}\n",
    );
    let report = claude.scan();
    assert_eq!(report.skipped_records, 1);
    assert!(matches!(report.status, ProviderStatus::Degraded(_)));
}

// ------------------------------------------------------------------ Providers

#[test]
fn system_providers_have_distinct_stable_names() {
    let providers = system_usage_providers();
    let names: Vec<_> = providers.iter().map(|provider| provider.name()).collect();
    assert_eq!(names, ["claude_code", "codex"]);
}

/// Manual check against the records of this machine. Reads only; prints only
/// counters. Run with `PET_USAGE_PROBE_CLAUDE_DIR=<config dir>` and
/// `cargo test -p pet-sources --test usage probe -- --ignored --nocapture`.
#[test]
#[ignore = "reads real records; run by hand"]
fn probe_real_claude_records() {
    let Some(dir) = std::env::var_os("PET_USAGE_PROBE_CLAUDE_DIR") else {
        return;
    };
    let mut provider = ClaudeCodeProvider::new(Some(PathBuf::from(&dir)));
    provider
        .restore_cursors(&initialized_state(Path::new(&dir)))
        .unwrap();
    let report = provider.scan();
    println!(
        "files_read={} skipped_records={} usage={:?} status={:?}",
        report.files_read, report.skipped_records, report.usage, report.status
    );
    assert!(!matches!(report.status, ProviderStatus::Unavailable(_)));
    let again = provider.scan();
    assert_eq!(
        again.usage, NONE,
        "a second scan of real records counts nothing"
    );
}
