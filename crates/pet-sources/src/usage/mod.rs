//! AI token usage, read from the local records of AI coding tools (ADR-004).
//!
//! A [`UsageProvider`] scans one tool's records and reports how many tokens
//! appeared since the previous scan. Providers only ever read the token
//! counters and request identifiers of a record: no message text is
//! deserialized, logged, stored or sent anywhere, and nothing here touches the
//! network.
//!
//! | Provider | Records | Root override |
//! |---|---|---|
//! | [`ClaudeCodeProvider`] | `projects/**/*.jsonl` | `CLAUDE_CONFIG_DIR`, else `~/.claude` |
//! | [`CodexProvider`] | `sessions/**/rollout-*.jsonl` | `CODEX_HOME`, else `~/.codex` |
//!
//! # Counting rules
//!
//! - The first scan of a records root only positions cursors at the end of the
//!   files that exist; history is not counted. Files first seen by a later scan
//!   are read from their start. The baseline belongs to the root (canonical
//!   path): records that appear only later, or a different root, get a new
//!   baseline instead of being credited; the same directory spelled differently
//!   keeps its cursors.
//! - Only complete lines are consumed; a half-written last line waits for the
//!   next scan.
//! - Repeated records of one request are counted once (see each provider).
//! - A file that shrank or was replaced is read again from the start, without
//!   crediting what was already credited.
//! - A record in an unknown shape is skipped and the scan reports
//!   [`ProviderStatus::Degraded`]; the provider keeps working.
//!
//! # Persistence
//!
//! The host stores [`UsageProvider::export_cursors`] in `cursors.json` under
//! the provider's [`name`](UsageProvider::name) and hands it back through
//! [`UsageProvider::restore_cursors`] before the first scan. Persist it when a
//! scan reports `cursors_changed`. Without restored state a restart is a new
//! "first scan": usage written while the app was closed would not be counted.
//!
//! The state is small for idle history: dedup keys are kept only for files
//! modified within the last day, at most 1024 per file, so it grows with recent
//! activity, not with the 30 days of transcripts on disk.

mod claude_code;
mod codex;
mod cursor;
mod scanner;

use std::ffi::OsString;
use std::path::PathBuf;

use pet_core::TokenUsage;
use serde_json::Value;

pub use claude_code::{CLAUDE_CODE_PROVIDER_NAME, ClaudeCodeProvider};
pub use codex::{CODEX_PROVIDER_NAME, CodexProvider};
pub use cursor::CursorStateError;

/// A source of AI token usage.
pub trait UsageProvider: Send {
    /// Stable key for this provider's entry in `cursors.json`.
    fn name(&self) -> &'static str;

    /// Reads whatever was added to the tool's records since the last scan.
    /// Never panics on bad input and never fails as a whole: problems show up
    /// in [`ScanReport::status`].
    fn scan(&mut self) -> ScanReport;

    /// The provider's cursor state, to be stored by the host.
    fn export_cursors(&self) -> Value;

    /// Loads state previously produced by [`export_cursors`](Self::export_cursors).
    /// Call before the first scan. On error the provider keeps its fresh
    /// state, so the next scan is a first scan.
    fn restore_cursors(&mut self, state: &Value) -> Result<(), CursorStateError>;
}

/// How a provider is doing, as of its latest scan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProviderStatus {
    /// Records were read normally (including "nothing new").
    #[default]
    Ok,
    /// The tool's records directory does not exist: the tool is not installed
    /// or has never run. Checked again on every scan.
    Unavailable(String),
    /// Some records or files could not be read and were skipped; the rest was
    /// counted. The message names only counts and file paths, never content.
    Degraded(String),
}

/// What one [`UsageProvider::scan`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanReport {
    /// Tokens newly seen, by kind. All zero on a provider's first scan.
    pub usage: TokenUsage,
    pub status: ProviderStatus,
    /// The exported cursors differ from before; the host should store them.
    pub cursors_changed: bool,
    /// Files opened and read this scan.
    pub files_read: usize,
    /// Records that looked like usage but were skipped as unreadable.
    pub skipped_records: u64,
}

/// The providers for the tools installed (or not) on this machine, with
/// roots resolved from the environment. Providers whose tool is absent report
/// [`ProviderStatus::Unavailable`] until its records appear.
pub fn system_usage_providers() -> Vec<Box<dyn UsageProvider>> {
    vec![
        Box::new(ClaudeCodeProvider::from_env()),
        Box::new(CodexProvider::from_env()),
    ]
}

pub(crate) fn add_usage(a: TokenUsage, b: TokenUsage) -> TokenUsage {
    TokenUsage {
        input: a.input.saturating_add(b.input),
        output: a.output.saturating_add(b.output),
        cache_write: a.cache_write.saturating_add(b.cache_write),
        cache_read: a.cache_read.saturating_add(b.cache_read),
    }
}

/// Plain substring search, used as a cheap pre-filter before JSON parsing.
pub(crate) fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    let mut from = 0;
    while let Some(position) = haystack[from..].iter().position(|&byte| byte == first) {
        let start = from + position + 1;
        if haystack[start..].starts_with(rest) {
            return true;
        }
        from = start;
    }
    false
}

/// Claude Code's configuration directory: a non-empty override, else
/// `<home>/.claude`.
pub(crate) fn claude_config_dir(
    override_dir: Option<OsString>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    resolve_root(override_dir, home, ".claude")
}

/// Codex's home directory: a non-empty override, else `<home>/.codex`.
pub(crate) fn codex_home(override_dir: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    resolve_root(override_dir, home, ".codex")
}

fn resolve_root(
    override_dir: Option<OsString>,
    home: Option<PathBuf>,
    default_name: &str,
) -> Option<PathBuf> {
    match override_dir {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => home.map(|home| home.join(default_name)),
    }
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contains_bytes_finds_needles() {
        assert!(contains_bytes(b"abc\"usage\"def", b"\"usage\""));
        assert!(contains_bytes(b"\"usage\"", b"\"usage\""));
        assert!(!contains_bytes(b"abc\"usag", b"\"usage\""));
        assert!(!contains_bytes(b"", b"x"));
        // A false start right before the real match.
        assert!(contains_bytes(b"\"us\"usage\"", b"\"usage\""));
    }

    #[test]
    fn root_override_wins_unless_empty() {
        let home = Some(PathBuf::from("/home/u"));
        assert_eq!(
            claude_config_dir(Some("/custom".into()), home.clone()),
            Some(PathBuf::from("/custom"))
        );
        assert_eq!(
            claude_config_dir(Some("".into()), home.clone()),
            Some(PathBuf::from("/home/u/.claude"))
        );
        assert_eq!(
            codex_home(None, home),
            Some(PathBuf::from("/home/u/.codex"))
        );
        assert_eq!(codex_home(None, None), None);
    }
}
