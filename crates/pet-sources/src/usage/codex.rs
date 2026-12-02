//! Codex CLI provider.
//!
//! Sessions live in `<codex home>/sessions/YYYY/MM/DD/rollout-*.jsonl`. A
//! usage line looks like `{"type":"event_msg","payload":{"type":"token_count",
//! "info":{"total_token_usage":{...}}}}`; `info` may be `null`.
//!
//! `total_token_usage` is a running total for the session, so the provider
//! keeps the highest total seen per file and credits only the growth. That one
//! rule absorbs repeated lines and re-reads. Fork sessions that copy their
//! parent's history are counted again (a known limitation of this format
//! without a cross-file request id).
//!
//! `archived_sessions/` is not scanned: a session moves there from
//! `sessions/` with its content unchanged, so reading it would count it twice.
//!
//! Field names follow community documentation; no Codex records were
//! available to verify them against. Unexpected shapes are skipped and
//! reported as [`ProviderStatus::Degraded`](super::ProviderStatus).

use std::path::PathBuf;

use pet_core::TokenUsage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cursor::CursorStateError;
use super::scanner::{
    Format, LineOutcome, Listing, Scanner, canonical_root, list_dirs, list_files,
};
use super::{ScanReport, UsageProvider, contains_bytes};

/// Key under which the host stores this provider's cursors.
pub const CODEX_PROVIDER_NAME: &str = "codex";

/// `sessions/YYYY/MM/DD` is three levels deep; one extra level of slack.
const MAX_SESSION_DEPTH: usize = 4;

/// Reads token usage from Codex CLI's local session files.
pub struct CodexProvider {
    scanner: Scanner<CodexFormat>,
}

impl CodexProvider {
    /// `codex_home` is Codex's home directory (the one holding `sessions/`);
    /// `None` means it could not be determined, which the provider reports as
    /// unavailable.
    pub fn new(codex_home: Option<PathBuf>) -> Self {
        Self {
            scanner: Scanner::new(CodexFormat { codex_home }),
        }
    }

    /// Uses `CODEX_HOME`, else `~/.codex`.
    pub fn from_env() -> Self {
        Self::new(super::codex_home(
            std::env::var_os("CODEX_HOME"),
            super::home_dir(),
        ))
    }
}

impl UsageProvider for CodexProvider {
    fn name(&self) -> &'static str {
        CODEX_PROVIDER_NAME
    }

    fn scan(&mut self) -> ScanReport {
        self.scanner.scan()
    }

    fn export_cursors(&self) -> Value {
        self.scanner.export()
    }

    fn restore_cursors(&mut self, state: &Value) -> Result<(), CursorStateError> {
        self.scanner.restore(state)
    }
}

pub(crate) struct CodexFormat {
    codex_home: Option<PathBuf>,
}

/// Highest running total seen in one file: `[input (without cached), output,
/// cache_read]`. `None` until the file's first `token_count`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HighWater {
    totals: Option<[u64; 3]>,
}

pub(crate) fn is_codex_rollout(file_name: &str) -> bool {
    file_name.starts_with("rollout-") && file_name.ends_with(".jsonl")
}

impl Format for CodexFormat {
    type Payload = HighWater;

    fn discover(&self) -> Listing {
        let mut listing = Listing {
            files: Vec::new(),
            root: None,
            unlisted: Vec::new(),
        };
        let Some(codex_home) = &self.codex_home else {
            return listing;
        };
        let codex_home = canonical_root(codex_home);
        let sessions = codex_home.join("sessions");
        if !sessions.is_dir() {
            return listing;
        }
        listing.root = Some(codex_home);

        let mut stack = vec![(sessions, 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            for file in list_files(&dir, &mut listing.unlisted) {
                let is_rollout = file
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(is_codex_rollout);
                if is_rollout {
                    listing.files.push(file);
                }
            }
            if depth < MAX_SESSION_DEPTH {
                for child in list_dirs(&dir, &mut listing.unlisted) {
                    stack.push((child, depth + 1));
                }
            }
        }
        listing.files.sort();
        listing
    }

    fn handle_line(state: &mut HighWater, line: &[u8]) -> LineOutcome {
        // Cheap filter: most lines are not usage records and are never parsed.
        if !contains_bytes(line, br#""token_count""#) {
            return LineOutcome::Ignored;
        }
        let Ok(record) = serde_json::from_slice::<CodexRecord>(line) else {
            return LineOutcome::Malformed;
        };
        let Some(payload) = record.payload else {
            return LineOutcome::Ignored;
        };
        if payload.kind.as_deref() != Some("token_count") {
            return LineOutcome::Ignored;
        }
        // `info: null` is a rate-limit ping, not a usage record.
        let Some(totals) = payload.info.and_then(|info| info.total_token_usage) else {
            return LineOutcome::Ignored;
        };
        if totals.input_tokens.is_none()
            && totals.cached_input_tokens.is_none()
            && totals.output_tokens.is_none()
        {
            return LineOutcome::Ignored;
        }

        // OpenAI counts cached tokens inside `input_tokens`; report them apart.
        // Reasoning tokens are part of `output_tokens` and not added again.
        let cached = totals.cached_input_tokens.unwrap_or(0);
        let current = [
            totals.input_tokens.unwrap_or(0).saturating_sub(cached),
            totals.output_tokens.unwrap_or(0),
            cached,
        ];
        let before = state.totals.unwrap_or([0; 3]);
        let mut high = before;
        let mut delta = [0u64; 3];
        for index in 0..3 {
            high[index] = before[index].max(current[index]);
            delta[index] = high[index] - before[index];
        }
        state.totals = Some(high);

        if delta == [0; 3] {
            return LineOutcome::Ignored;
        }
        LineOutcome::Credit(TokenUsage {
            input: delta[0],
            output: delta[1],
            cache_write: 0,
            cache_read: delta[2],
        })
    }

    fn is_primed(state: &HighWater) -> bool {
        state.totals.is_some()
    }

    fn unavailable_reason(&self) -> String {
        match &self.codex_home {
            Some(_) => "Codex sessions directory not found".to_owned(),
            None => "Codex home directory could not be determined".to_owned(),
        }
    }
}

// Only counters are declared; everything else in a line is skipped unread.

#[derive(Deserialize)]
struct CodexRecord {
    payload: Option<CodexPayload>,
}

#[derive(Deserialize)]
struct CodexPayload {
    #[serde(rename = "type")]
    kind: Option<String>,
    info: Option<CodexInfo>,
}

#[derive(Deserialize)]
struct CodexInfo {
    total_token_usage: Option<CodexTotals>,
}

#[derive(Deserialize)]
struct CodexTotals {
    input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}
