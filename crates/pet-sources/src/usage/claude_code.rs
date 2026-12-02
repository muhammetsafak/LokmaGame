//! Claude Code provider.
//!
//! Records live in `<config dir>/projects/<project>/<session>.jsonl`, with
//! sub-agent transcripts in `<session>/subagents/*.jsonl`. Assistant lines
//! carry `message.usage` and the pair `(message.id, requestId)`.
//!
//! One request is written as several lines (one per content block) that repeat
//! the same usage, and streaming placeholders can understate it. So counts are
//! deduplicated per file on that key: the largest value seen per field is kept
//! and only the growth is credited.
//!
//! The record layout is not a published contract. Field names here were
//! checked against records on a real machine; anything unexpected is skipped
//! and reported as [`ProviderStatus::Degraded`](super::ProviderStatus).

use std::path::PathBuf;

use pet_core::TokenUsage;
use serde::Deserialize;
use serde_json::Value;

use super::cursor::{CursorStateError, SeenWindow, fnv1a, fnv1a_continue};
use super::scanner::{
    Format, LineOutcome, Listing, Scanner, canonical_root, list_dirs, list_files,
};
use super::{ScanReport, UsageProvider, contains_bytes};

/// Key under which the host stores this provider's cursors.
pub const CLAUDE_CODE_PROVIDER_NAME: &str = "claude_code";

/// Reads token usage from Claude Code's local transcripts.
pub struct ClaudeCodeProvider {
    scanner: Scanner<ClaudeFormat>,
}

impl ClaudeCodeProvider {
    /// `config_dir` is Claude Code's configuration directory (the one holding
    /// `projects/`); `None` means it could not be determined, which the
    /// provider reports as unavailable.
    pub fn new(config_dir: Option<PathBuf>) -> Self {
        Self {
            scanner: Scanner::new(ClaudeFormat { config_dir }),
        }
    }

    /// Uses `CLAUDE_CONFIG_DIR`, else `~/.claude`.
    pub fn from_env() -> Self {
        Self::new(super::claude_config_dir(
            std::env::var_os("CLAUDE_CONFIG_DIR"),
            super::home_dir(),
        ))
    }
}

impl UsageProvider for ClaudeCodeProvider {
    fn name(&self) -> &'static str {
        CLAUDE_CODE_PROVIDER_NAME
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

pub(crate) struct ClaudeFormat {
    config_dir: Option<PathBuf>,
}

/// Transcript files that must not be read: orphaned copies and superseded
/// backups hold records that already exist in the live transcript.
pub(crate) fn is_claude_transcript(file_name: &str) -> bool {
    file_name.ends_with(".jsonl")
        && !file_name.contains(".orphaned-")
        && !file_name.contains(".superseded")
}

impl Format for ClaudeFormat {
    type Payload = SeenWindow;

    fn discover(&self) -> Listing {
        let mut listing = Listing {
            files: Vec::new(),
            root: None,
            unlisted: Vec::new(),
        };
        let Some(config_dir) = &self.config_dir else {
            return listing;
        };
        let config_dir = canonical_root(config_dir);
        let projects = config_dir.join("projects");
        if !projects.is_dir() {
            return listing;
        }
        listing.root = Some(config_dir);

        let mut candidates = Vec::new();
        for project in list_dirs(&projects, &mut listing.unlisted) {
            candidates.extend(list_files(&project, &mut listing.unlisted));
            for session in list_dirs(&project, &mut listing.unlisted) {
                let subagents = session.join("subagents");
                candidates.extend(list_files(&subagents, &mut listing.unlisted));
            }
        }
        listing.files = candidates
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(is_claude_transcript)
            })
            .collect();
        listing.files.sort();
        listing
    }

    fn handle_line(seen: &mut SeenWindow, line: &[u8]) -> LineOutcome {
        // Cheap filter: most lines are not usage records and are never parsed.
        if !contains_bytes(line, br#""usage""#) {
            return LineOutcome::Ignored;
        }
        // The record type first, on its own: a line that mentions "usage" but
        // is not an assistant record is none of our business, whatever shape
        // its other fields have.
        match serde_json::from_slice::<ClaudeKind>(line) {
            Ok(ClaudeKind { kind }) if kind.as_deref() == Some("assistant") => {}
            Ok(_) => return LineOutcome::Ignored,
            Err(_) => return LineOutcome::Malformed,
        }
        let Ok(record) = serde_json::from_slice::<ClaudeRecord>(line) else {
            return LineOutcome::Malformed;
        };
        let Some(message) = record.message else {
            return LineOutcome::Ignored;
        };
        let Some(usage) = message.usage else {
            return LineOutcome::Ignored;
        };
        let counts = [
            usage.input_tokens.unwrap_or(0),
            usage.output_tokens.unwrap_or(0),
            usage.cache_creation_input_tokens.unwrap_or(0),
            usage.cache_read_input_tokens.unwrap_or(0),
        ];
        if counts == [0; 4] {
            return LineOutcome::Ignored;
        }

        // Without any request identity a repeat cannot be told from a new
        // request, so the record is not counted.
        if message.id.is_none() && record.request_id.is_none() {
            return LineOutcome::Malformed;
        }
        let mut key = fnv1a(message.id.as_deref().unwrap_or("").as_bytes());
        key = fnv1a_continue(key, &[0]);
        key = fnv1a_continue(key, record.request_id.as_deref().unwrap_or("").as_bytes());

        let previous = seen.get(key).unwrap_or([0; 4]);
        let mut kept = previous;
        let mut delta = [0u64; 4];
        for index in 0..4 {
            kept[index] = previous[index].max(counts[index]);
            delta[index] = kept[index] - previous[index];
        }
        seen.put(key, kept);

        if delta == [0; 4] {
            return LineOutcome::Ignored;
        }
        LineOutcome::Credit(TokenUsage {
            input: delta[0],
            output: delta[1],
            cache_write: delta[2],
            cache_read: delta[3],
        })
    }

    fn compact(seen: &mut SeenWindow) -> bool {
        seen.clear()
    }

    fn unavailable_reason(&self) -> String {
        match &self.config_dir {
            Some(_) => "Claude Code transcripts directory not found".to_owned(),
            None => "Claude Code configuration directory could not be determined".to_owned(),
        }
    }
}

// Only identifiers and counters are declared. Everything else in a line,
// message content included, is skipped by the parser without being kept.

#[derive(Deserialize)]
struct ClaudeKind {
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct ClaudeRecord {
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    message: Option<ClaudeMessage>,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    id: Option<String>,
    usage: Option<ClaudeUsage>,
}

#[derive(Deserialize)]
struct ClaudeUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
}
