//! The scan engine shared by every provider.
//!
//! A [`Format`] knows where a tool keeps its records and how to read the token
//! counts out of one line. The [`Scanner`] does everything else: cursors,
//! partial lines, truncation, the first-scan baseline.
//!
//! The first scan of a provider's life does not count history: for every file
//! that exists it positions the cursor after the last complete line, and
//! *primes* the dedup state from the tail of the file so that a request that is
//! still streaming is not credited twice. Every later scan reads newly seen
//! files from the start.
//!
//! "First scan" is tied to a records root, not to the provider object: the
//! cursor book remembers the canonical root it was taken for. A root that
//! appears only later (the tool gets installed, an environment variable is
//! seen for the first time) or a different root (another config directory)
//! starts a new baseline, so history on disk is never credited. The same
//! directory spelled differently canonicalizes to the same root.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use pet_core::TokenUsage;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::cursor::{CursorBook, CursorStateError, FINGERPRINT_MAX_LEN, FileCursor, fnv1a};
use super::{ProviderStatus, ScanReport, add_usage};

/// A single record may not be longer than this; longer ones are skipped
/// without being held in memory.
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// How much of a file's tail the first-scan baseline looks at first.
const PRIME_WINDOW_BYTES: u64 = 1024 * 1024;

/// What one record line meant.
pub(crate) enum LineOutcome {
    /// New tokens to credit.
    Credit(TokenUsage),
    /// Not a usage record, or one without usable counts.
    Ignored,
    /// Looked like a usage record but could not be read.
    Malformed,
}

/// Result of looking for a tool's record files.
pub(crate) struct Listing {
    pub files: Vec<PathBuf>,
    /// The tool's root directory, canonicalized, once its records directory
    /// exists; `None` when the tool has no records here. File paths in `files`
    /// are built from this value, so they do not depend on how the root was
    /// spelled.
    pub root: Option<PathBuf>,
    /// Directories that exist but could not be listed (permissions, I/O
    /// errors). Files below them are unknown to this listing, so absent files
    /// prove nothing and cursors are not pruned while this is non-empty.
    pub unlisted: Vec<PathBuf>,
}

impl Listing {
    fn complete(&self) -> bool {
        self.unlisted.is_empty()
    }
}

/// A tool's record layout and line format.
pub(crate) trait Format {
    /// Dedup state kept next to each file cursor.
    type Payload: Default + Clone + PartialEq + Serialize + DeserializeOwned;

    fn discover(&self) -> Listing;

    /// Reads one record line (no trailing newline) and updates the dedup state.
    fn handle_line(payload: &mut Self::Payload, line: &[u8]) -> LineOutcome;

    /// Whether the baseline has seen enough of a file's tail to start from.
    /// When `false` the baseline widens its window up to the whole file.
    fn is_primed(_payload: &Self::Payload) -> bool {
        true
    }

    /// Drops dedup state that is no longer needed for a file that has been
    /// idle for a long time. Returns whether anything changed.
    fn compact(_payload: &mut Self::Payload) -> bool {
        false
    }

    /// Shown when the records directory does not exist.
    fn unavailable_reason(&self) -> String;
}

/// Files untouched for this long no longer keep their dedup keys: duplicates
/// of one request are written within moments of each other.
const DEDUP_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;

pub(crate) struct Scanner<F: Format> {
    format: F,
    book: CursorBook<F::Payload>,
}

impl<F: Format> Scanner<F> {
    pub fn new(format: F) -> Self {
        Self {
            format,
            book: CursorBook::new(),
        }
    }

    pub fn export(&self) -> Value {
        serde_json::to_value(&self.book).unwrap_or(Value::Null)
    }

    pub fn restore(&mut self, state: &Value) -> Result<(), CursorStateError> {
        if state.is_null() {
            return Ok(());
        }
        let book: CursorBook<F::Payload> = serde_json::from_value(state.clone())
            .map_err(|error| CursorStateError(error.to_string()))?;
        self.book = book;
        Ok(())
    }

    pub fn scan(&mut self) -> ScanReport {
        let mut report = ScanReport::default();
        let listing = self.format.discover();
        let mut problems = Problems::default();

        // No records here (yet): leave the book alone. Nothing is baselined, so
        // when the records show up their history is taken as the baseline
        // rather than counted.
        let Some(root) = &listing.root else {
            report.status = ProviderStatus::Unavailable(self.format.unavailable_reason());
            return report;
        };
        let root_key = root.to_string_lossy().into_owned();
        if self.book.root.as_deref() != Some(root_key.as_str()) {
            self.book = CursorBook::new();
            self.book.root = Some(root_key);
            report.cursors_changed = true;
        }
        let baseline = !self.book.initialized;
        if !listing.complete() {
            problems.unlisted_dirs = true;
        }
        // Paths (directories, or files that could not be opened) that were
        // out of reach while the baseline was being taken: whatever first
        // shows up below them is history, whenever that is.
        let pending: Vec<PathBuf> = self.book.pending_paths.iter().map(PathBuf::from).collect();
        let in_baseline_scope =
            |path: &Path| baseline || pending.iter().any(|root| path.starts_with(root));
        // Historical paths that were still out of reach in this scan.
        let mut unreached: Vec<String> = Vec::new();

        let mut present = BTreeSet::new();
        for path in &listing.files {
            let key = path.to_string_lossy().into_owned();
            present.insert(key.clone());
            let Ok(meta) = fs::metadata(path) else {
                // Vanished, or not even stat-able. If it belongs to the
                // baseline it must not be read from its start later.
                if in_baseline_scope(path) {
                    unreached.push(key);
                }
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let existing = self.book.files.remove(&key);
            let known = existing.is_some();
            let mut cursor = existing.unwrap_or_else(FileCursor::new);
            let historical = in_baseline_scope(path);
            let result = process_file::<F>(
                path,
                &meta,
                &mut cursor,
                known,
                historical,
                &mut report,
                &mut problems,
            );
            match result {
                Ok(changed) => {
                    report.cursors_changed |= changed || !known;
                    if cursor.mtime_ms < now_ms() - DEDUP_RETENTION_MS {
                        report.cursors_changed |= F::compact(&mut cursor.payload);
                    }
                    self.book.files.insert(key, cursor);
                }
                Err(_) => {
                    // The cursor reflects exactly what was consumed before the
                    // error, so keeping it loses and re-counts nothing.
                    problems.unreadable_files += 1;
                    if known || cursor.offset > 0 {
                        self.book.files.insert(key, cursor);
                    } else if historical {
                        // Never positioned: keep it pending instead of letting
                        // the next scan take it for a new file.
                        unreached.push(key);
                    }
                }
            }
        }

        if listing.complete() {
            let before = self.book.files.len();
            self.book.files.retain(|key, _| present.contains(key));
            if self.book.files.len() != before {
                report.cursors_changed = true;
            }
        }
        // Everything unreadable inside the baseline's scope stays pending at
        // any depth: a pending directory that opens up may contain further
        // unreadable directories, and those inherit the scope. Pending paths
        // that were reached this time had their files baselined above and are
        // released.
        unreached.extend(
            listing
                .unlisted
                .iter()
                .filter(|dir| in_baseline_scope(dir))
                .map(|dir| dir.to_string_lossy().into_owned()),
        );
        unreached.sort();
        unreached.dedup();
        if unreached != self.book.pending_paths {
            self.book.pending_paths = unreached;
            report.cursors_changed = true;
        }
        if baseline {
            self.book.initialized = true;
            report.cursors_changed = true;
        }

        report.status = problems.status();
        report.skipped_records = problems.malformed;
        report
    }
}

/// What went wrong during one scan; turned into a [`ProviderStatus`].
#[derive(Default)]
struct Problems {
    malformed: u64,
    /// Byte offset of the first unreadable record, for the status message.
    first_malformed: Option<(String, u64)>,
    unreadable_files: u64,
    unlisted_dirs: bool,
}

impl Problems {
    fn status(&self) -> ProviderStatus {
        let mut parts = Vec::new();
        if self.malformed > 0 {
            let mut part = format!("{} unreadable record(s)", self.malformed);
            if let Some((path, offset)) = &self.first_malformed {
                part.push_str(&format!(" (first in {path} at byte {offset})"));
            }
            parts.push(part);
        }
        if self.unreadable_files > 0 {
            parts.push(format!(
                "{} file(s) could not be read",
                self.unreadable_files
            ));
        }
        if self.unlisted_dirs {
            parts.push("some directories could not be listed".to_owned());
        }
        if parts.is_empty() {
            ProviderStatus::Ok
        } else {
            ProviderStatus::Degraded(parts.join("; "))
        }
    }
}

/// Scans one file, updating `cursor` in place. Returns whether the cursor
/// changed. `cursor` is kept consistent with the lines consumed so far even
/// when an I/O error cuts the scan short.
fn process_file<F: Format>(
    path: &Path,
    meta: &fs::Metadata,
    cursor: &mut FileCursor<F::Payload>,
    resume: bool,
    baseline: bool,
    report: &mut ScanReport,
    problems: &mut Problems,
) -> io::Result<bool> {
    let len = meta.len();
    let mtime_ms = mtime_ms(meta);

    // First scan, file not seen before: position at the end, credit nothing.
    if baseline && !resume {
        let mut file = File::open(path)?;
        *cursor = prime::<F>(&mut file, len)?;
        cursor.size = len;
        cursor.mtime_ms = mtime_ms;
        refresh_fingerprint(&mut file, cursor)?;
        return Ok(true);
    }

    if cursor.size == len && cursor.mtime_ms == mtime_ms && cursor.fingerprint_len > 0 {
        return Ok(false);
    }
    // A file that shrank below the offset was truncated or rewritten.
    if len < cursor.offset {
        cursor.reset();
    }

    let mut file = File::open(path)?;
    if cursor.fingerprint_len > 0 && !fingerprint_matches(&mut file, cursor)? {
        cursor.reset();
    }

    file.seek(SeekFrom::Start(cursor.offset))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf = Vec::new();
    loop {
        match read_line(&mut reader, &mut buf, MAX_LINE_BYTES)? {
            Line::Complete(consumed) => {
                match F::handle_line(&mut cursor.payload, trim_cr(&buf)) {
                    LineOutcome::Credit(usage) => {
                        report.usage = add_usage(report.usage, usage);
                    }
                    LineOutcome::Ignored => {}
                    LineOutcome::Malformed => note_malformed(problems, path, cursor.offset),
                }
                cursor.offset += consumed;
            }
            Line::Oversized(consumed) => {
                note_malformed(problems, path, cursor.offset);
                cursor.offset += consumed;
            }
            // A line without its newline yet: leave it for the next scan.
            Line::Partial | Line::Eof => break,
        }
    }
    report.files_read += 1;

    cursor.size = len;
    cursor.mtime_ms = mtime_ms;
    let mut file = reader.into_inner();
    refresh_fingerprint(&mut file, cursor)?;
    Ok(true)
}

fn note_malformed(problems: &mut Problems, path: &Path, offset: u64) {
    problems.malformed += 1;
    if problems.first_malformed.is_none() {
        problems.first_malformed = Some((path.to_string_lossy().into_owned(), offset));
    }
}

/// Builds the baseline cursor of a file: reads only the tail, credits nothing.
fn prime<F: Format>(file: &mut File, len: u64) -> io::Result<FileCursor<F::Payload>> {
    let mut window = PRIME_WINDOW_BYTES;
    loop {
        let start = len.saturating_sub(window);
        let (cursor, found_boundary) = prime_window::<F>(file, start)?;
        let primed = F::is_primed(&cursor.payload);
        if start == 0 || (found_boundary && primed) {
            return Ok(cursor);
        }
        window = window.saturating_mul(4);
    }
}

/// Reads complete lines from `start` to the end of the file. Returns the
/// cursor and whether a line boundary was found when `start` is mid-file.
fn prime_window<F: Format>(
    file: &mut File,
    start: u64,
) -> io::Result<(FileCursor<F::Payload>, bool)> {
    let mut cursor = FileCursor::<F::Payload>::new();
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::with_capacity(64 * 1024, &mut *file);
    let mut buf = Vec::new();
    let mut offset = start;
    let mut found_boundary = start == 0;

    if start > 0 {
        // The window begins mid-line: drop the rest of that line.
        match read_line(&mut reader, &mut buf, 0)? {
            Line::Complete(consumed) | Line::Oversized(consumed) => {
                offset += consumed;
                found_boundary = true;
            }
            Line::Partial | Line::Eof => {
                cursor.offset = start;
                return Ok((cursor, false));
            }
        }
    }
    loop {
        match read_line(&mut reader, &mut buf, MAX_LINE_BYTES)? {
            Line::Complete(consumed) => {
                // History: the outcome is dropped, the dedup state is kept.
                let _ = F::handle_line(&mut cursor.payload, trim_cr(&buf));
                offset += consumed;
            }
            Line::Oversized(consumed) => offset += consumed,
            Line::Partial | Line::Eof => break,
        }
    }
    cursor.offset = offset;
    Ok((cursor, found_boundary))
}

enum Line {
    /// A full line; the value is the bytes consumed including the newline.
    Complete(u64),
    /// A full line longer than the limit, skipped without being kept.
    Oversized(u64),
    /// The file ends before the line's newline.
    Partial,
    Eof,
}

/// Reads one `\n`-terminated line into `buf` (without the newline). A line
/// longer than `max` is consumed but not stored. Bytes of a partial last line
/// are consumed from the reader but not reported, so the caller's offset stays
/// at the line's start.
fn read_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>, max: usize) -> io::Result<Line> {
    buf.clear();
    let mut consumed: u64 = 0;
    let mut oversized = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if consumed == 0 {
                Line::Eof
            } else {
                Line::Partial
            });
        }
        let newline = available.iter().position(|&byte| byte == b'\n');
        let chunk_len = newline.unwrap_or(available.len());
        if !oversized {
            if buf.len() + chunk_len > max {
                oversized = true;
                buf.clear();
            } else {
                buf.extend_from_slice(&available[..chunk_len]);
            }
        }
        let take = newline.map_or(available.len(), |index| index + 1);
        reader.consume(take);
        consumed += take as u64;
        if newline.is_some() {
            return Ok(if oversized {
                Line::Oversized(consumed)
            } else {
                Line::Complete(consumed)
            });
        }
    }
}

fn trim_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Canonical form of a root directory, so one directory has one identity
/// however it was spelled. Falls back to the path as given.
pub(crate) fn canonical_root(dir: &Path) -> PathBuf {
    fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

fn mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Reads up to [`FINGERPRINT_MAX_LEN`] leading bytes.
fn read_prefix(file: &mut File, wanted: usize) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::with_capacity(wanted);
    file.by_ref().take(wanted as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn fingerprint_matches<P>(file: &mut File, cursor: &FileCursor<P>) -> io::Result<bool> {
    let wanted = cursor.fingerprint_len as usize;
    let prefix = read_prefix(file, wanted)?;
    Ok(prefix.len() == wanted && fnv1a(&prefix) == cursor.fingerprint)
}

/// Records the file's prefix hash, extending it while the file is still
/// shorter than [`FINGERPRINT_MAX_LEN`]. The stored prefix was already
/// verified against the file, so growing it keeps the check sound.
fn refresh_fingerprint<P>(file: &mut File, cursor: &mut FileCursor<P>) -> io::Result<()> {
    if cursor.fingerprint_len as usize >= FINGERPRINT_MAX_LEN {
        return Ok(());
    }
    let prefix = read_prefix(file, FINGERPRINT_MAX_LEN)?;
    cursor.fingerprint_len = prefix.len() as u32;
    cursor.fingerprint = fnv1a(&prefix);
    Ok(())
}

/// Lists the regular files directly inside `dir`. A directory that cannot be
/// read is added to `unlisted`.
pub(crate) fn list_files(dir: &Path, unlisted: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in read_entries(dir, unlisted) {
        if entry.file_type().is_ok_and(|kind| kind.is_file()) {
            files.push(entry.path());
        }
    }
    files
}

/// Lists the sub-directories of `dir`. Symlinks are not followed.
pub(crate) fn list_dirs(dir: &Path, unlisted: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for entry in read_entries(dir, unlisted) {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            dirs.push(entry.path());
        }
    }
    dirs
}

fn read_entries(dir: &Path, unlisted: &mut Vec<PathBuf>) -> Vec<fs::DirEntry> {
    match fs::read_dir(dir) {
        Ok(entries) => entries.filter_map(Result::ok).collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(_) => {
            unlisted.push(dir.to_path_buf());
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A format with a hand-set listing: one input token per non-empty line.
    struct Stub {
        root: PathBuf,
        files: Vec<PathBuf>,
        unlisted: Vec<PathBuf>,
    }

    impl Format for Stub {
        type Payload = u64;

        fn discover(&self) -> Listing {
            Listing {
                files: self.files.clone(),
                root: Some(self.root.clone()),
                unlisted: self.unlisted.clone(),
            }
        }

        fn handle_line(_: &mut u64, line: &[u8]) -> LineOutcome {
            if line.is_empty() {
                return LineOutcome::Ignored;
            }
            LineOutcome::Credit(TokenUsage {
                input: 1,
                ..TokenUsage::default()
            })
        }

        fn unavailable_reason(&self) -> String {
            String::new()
        }
    }

    fn pending_len(scanner: &Scanner<Stub>) -> usize {
        scanner.export()["pending_paths"].as_array().unwrap().len()
    }

    #[test]
    fn directory_unreadable_at_baseline_is_baselined_when_it_opens_up() {
        let dir = tempfile::tempdir().unwrap();
        let hidden_dir = dir.path().join("hidden");
        fs::create_dir(&hidden_dir).unwrap();
        let readable = dir.path().join("readable.txt");
        let hidden = hidden_dir.join("hidden.txt");
        fs::write(&readable, "x\nx\n").unwrap();
        fs::write(&hidden, "x\nx\nx\n").unwrap();

        let mut scanner = Scanner::new(Stub {
            root: canonical_root(dir.path()),
            files: vec![canonical_root(&readable)],
            unlisted: vec![canonical_root(&hidden_dir)],
        });
        let first = scanner.scan();
        assert_eq!(first.usage, TokenUsage::default());
        assert!(matches!(first.status, ProviderStatus::Degraded(_)));
        // The baseline is done; only the unreadable directory stays pending.
        assert_eq!(scanner.export()["initialized"], serde_json::json!(true));
        assert_eq!(pending_len(&scanner), 1);

        // The directory stays unreadable for good, and a new file appears next
        // to it: it counts from its start, as after any finished baseline.
        let fresh = dir.path().join("fresh.txt");
        fs::write(&fresh, "x\n").unwrap();
        scanner.format.files.push(canonical_root(&fresh));
        assert_eq!(scanner.scan().usage.input, 1);
        assert_eq!(scanner.scan().usage, TokenUsage::default());

        // The directory becomes readable. Its history is still baseline, not
        // a new file.
        scanner.format.files.push(canonical_root(&hidden));
        scanner.format.unlisted.clear();
        let opened = scanner.scan();
        assert_eq!(opened.usage, TokenUsage::default());
        assert_eq!(opened.status, ProviderStatus::Ok);
        assert!(opened.cursors_changed);
        assert_eq!(pending_len(&scanner), 0);

        // Released: a file first seen in that directory now counts normally.
        let later = hidden_dir.join("later.txt");
        fs::write(&later, "x\n").unwrap();
        scanner.format.files.push(canonical_root(&later));
        assert_eq!(scanner.scan().usage.input, 1);
    }

    #[test]
    fn nested_unreadable_directories_are_baselined_at_every_depth() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().join("outer");
        let middle = outer.join("middle");
        let inner = middle.join("inner");
        fs::create_dir_all(&inner).unwrap();
        let in_outer = outer.join("o.txt");
        let in_middle = middle.join("m.txt");
        let in_inner = inner.join("i.txt");
        fs::write(&in_outer, "x\n").unwrap();
        fs::write(&in_middle, "x\nx\n").unwrap();
        fs::write(&in_inner, "x\nx\nx\n").unwrap();
        let canon = |path: &Path| canonical_root(path);

        // Baseline: `outer` cannot be listed at all.
        let mut scanner = Scanner::new(Stub {
            root: canon(dir.path()),
            files: Vec::new(),
            unlisted: vec![canon(&outer)],
        });
        assert_eq!(scanner.scan().usage, TokenUsage::default());
        assert_eq!(pending_len(&scanner), 1);

        // `outer` opens, but `middle` inside it is unreadable. `outer`'s own
        // file is history; `middle` must inherit the baseline scope.
        scanner.format.files = vec![canon(&in_outer)];
        scanner.format.unlisted = vec![canon(&middle)];
        assert_eq!(scanner.scan().usage, TokenUsage::default());
        assert_eq!(pending_len(&scanner), 1);

        // `middle` opens, `inner` below it is unreadable: same again.
        scanner.format.files = vec![canon(&in_outer), canon(&in_middle)];
        scanner.format.unlisted = vec![canon(&inner)];
        assert_eq!(scanner.scan().usage, TokenUsage::default());
        assert_eq!(pending_len(&scanner), 1);

        // `inner` opens: its old records are not credited either.
        scanner.format.files = vec![canon(&in_outer), canon(&in_middle), canon(&in_inner)];
        scanner.format.unlisted.clear();
        let report = scanner.scan();
        assert_eq!(report.usage, TokenUsage::default());
        assert_eq!(report.status, ProviderStatus::Ok);
        assert_eq!(pending_len(&scanner), 0);

        // With the scope released, new files count from their start.
        let fresh = inner.join("fresh.txt");
        fs::write(&fresh, "x\n").unwrap();
        scanner.format.files.push(canon(&fresh));
        assert_eq!(scanner.scan().usage.input, 1);
    }

    #[test]
    fn read_line_skips_oversized_lines_and_leaves_partial_ones() {
        let data = b"abc\nlonger than four\nok\npartial".to_vec();
        let mut reader = BufReader::new(Cursor::new(data));
        let mut buf = Vec::new();

        assert!(matches!(
            read_line(&mut reader, &mut buf, 4),
            Ok(Line::Complete(4))
        ));
        assert_eq!(buf, b"abc");
        assert!(matches!(
            read_line(&mut reader, &mut buf, 4),
            Ok(Line::Oversized(17))
        ));
        assert!(matches!(
            read_line(&mut reader, &mut buf, 4),
            Ok(Line::Complete(3))
        ));
        assert_eq!(buf, b"ok");
        assert!(matches!(
            read_line(&mut reader, &mut buf, 4),
            Ok(Line::Partial)
        ));
    }
}
