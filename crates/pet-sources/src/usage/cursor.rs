//! Per-file read positions.
//!
//! A cursor remembers how far into a file the provider has read, plus enough
//! about the file to notice that it was truncated or rewritten. Each provider
//! hangs its own dedup state ([`Format::Payload`](super::scanner::Format)) off
//! the cursor; that state survives a reset of the offset, so re-reading a
//! rewritten file does not credit the same tokens twice.
//!
//! The whole [`CursorBook`] serializes to JSON and is stored by the host under
//! `cursors.json` -> `providers.<name>`; this crate never touches that file.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;

use serde::{Deserialize, Serialize};

/// How many leading bytes identify a file (see [`FileCursor::fingerprint`]).
pub(crate) const FINGERPRINT_MAX_LEN: usize = 256;

/// Position and identity of one file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound(
    serialize = "P: Serialize",
    deserialize = "P: Deserialize<'de> + Default"
))]
pub(crate) struct FileCursor<P> {
    /// Byte offset just past the last complete line consumed.
    pub offset: u64,
    /// File size when it was last scanned.
    pub size: u64,
    /// Modification time (Unix ms) when it was last scanned.
    pub mtime_ms: i64,
    /// Number of leading bytes covered by `fingerprint` (0 = not computed).
    pub fingerprint_len: u32,
    /// FNV-1a hash of the first `fingerprint_len` bytes. Files are append-only,
    /// so a changed prefix means the file was replaced by a different one.
    pub fingerprint: u64,
    /// Provider-owned dedup state; kept when the offset is reset.
    #[serde(default)]
    pub payload: P,
}

impl<P: Default> FileCursor<P> {
    pub fn new() -> Self {
        Self {
            offset: 0,
            size: 0,
            mtime_ms: 0,
            fingerprint_len: 0,
            fingerprint: 0,
            payload: P::default(),
        }
    }

    /// The file shrank or was replaced: read it from the start again. The
    /// dedup payload is kept on purpose.
    pub fn reset(&mut self) {
        self.offset = 0;
        self.size = 0;
        self.mtime_ms = 0;
        self.fingerprint_len = 0;
        self.fingerprint = 0;
    }
}

/// All cursors of one provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound(
    serialize = "P: Serialize",
    deserialize = "P: Deserialize<'de> + Default"
))]
pub(crate) struct CursorBook<P> {
    /// Canonical records root this book was taken for. A different root means
    /// the cursors say nothing about it, and a new baseline is needed.
    #[serde(default)]
    pub root: Option<String>,
    /// `false` until the provider's very first scan has run. That scan only
    /// positions cursors at the end of the files that exist (history is not
    /// counted); later scans read newly seen files from the start.
    #[serde(default)]
    pub initialized: bool,
    /// Paths that were out of reach while the baseline was taken: directories
    /// that could not be listed (at any depth) and files that could not be
    /// opened. Whatever first appears at or below them is history too.
    #[serde(default)]
    pub pending_paths: Vec<String>,
    /// Keyed by file path.
    #[serde(default)]
    pub files: BTreeMap<String, FileCursor<P>>,
}

impl<P> CursorBook<P> {
    pub fn new() -> Self {
        Self {
            root: None,
            initialized: false,
            pending_paths: Vec::new(),
            files: BTreeMap::new(),
        }
    }
}

/// The saved cursor state could not be understood.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorStateError(pub(crate) String);

impl fmt::Display for CursorStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unreadable usage cursor state: {}", self.0)
    }
}

impl std::error::Error for CursorStateError {}

/// FNV-1a, 64 bit. Hand-written because the hashes are persisted and
/// `std`'s hashers make no stability promise across releases.
pub(crate) fn fnv1a(bytes: &[u8]) -> u64 {
    fnv1a_continue(0xcbf2_9ce4_8422_2325, bytes)
}

pub(crate) fn fnv1a_continue(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Most recent request keys remembered per file.
const SEEN_CAPACITY: usize = 1024;

/// Bounded, insertion-ordered map from a request key hash to the largest token
/// counts seen for it: `[input, output, cache_write, cache_read]`.
///
/// Duplicate records of one request are adjacent in practice, so a bounded
/// window of recent keys catches a duplicate even when it lands in a later
/// scan than its twin. Persisted as `[[hash, i, o, cw, cr], ...]`, oldest
/// first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Vec<[u64; 5]>", into = "Vec<[u64; 5]>")]
pub(crate) struct SeenWindow {
    values: HashMap<u64, [u64; 4]>,
    order: VecDeque<u64>,
}

impl SeenWindow {
    pub fn get(&self, key: u64) -> Option<[u64; 4]> {
        self.values.get(&key).copied()
    }

    /// Stores the counts for `key`, evicting the oldest key when full.
    pub fn put(&mut self, key: u64, counts: [u64; 4]) {
        if self.values.insert(key, counts).is_none() {
            self.order.push_back(key);
            while self.order.len() > SEEN_CAPACITY {
                if let Some(oldest) = self.order.pop_front() {
                    self.values.remove(&oldest);
                }
            }
        }
    }

    /// Forgets every key. Returns whether there was anything to forget.
    pub fn clear(&mut self) -> bool {
        let had_any = !self.order.is_empty();
        self.values.clear();
        self.order.clear();
        had_any
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.order.len()
    }
}

impl From<Vec<[u64; 5]>> for SeenWindow {
    fn from(entries: Vec<[u64; 5]>) -> Self {
        let mut window = Self::default();
        for [key, a, b, c, d] in entries {
            window.put(key, [a, b, c, d]);
        }
        window
    }
}

impl From<SeenWindow> for Vec<[u64; 5]> {
    fn from(window: SeenWindow) -> Self {
        window
            .order
            .iter()
            .filter_map(|key| {
                window
                    .values
                    .get(key)
                    .map(|[a, b, c, d]| [*key, *a, *b, *c, *d])
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seen_window_evicts_oldest_and_round_trips() {
        let mut window = SeenWindow::default();
        for key in 0..(SEEN_CAPACITY as u64 + 10) {
            window.put(key, [key, 0, 0, 0]);
        }
        assert_eq!(window.len(), SEEN_CAPACITY);
        assert_eq!(window.get(0), None);
        assert_eq!(window.get(10), Some([10, 0, 0, 0]));

        let json = serde_json::to_value(&window).unwrap();
        let back: SeenWindow = serde_json::from_value(json).unwrap();
        assert_eq!(back, window);
    }

    #[test]
    fn fnv1a_matches_reference_vector() {
        // Reference: FNV-1a 64 of "a".
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
    }
}
