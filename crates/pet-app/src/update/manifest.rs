//! `SHA256SUMS.txt`: parsing, picking this platform's archive, versions.
//!
//! The manifest is only parsed after its signature was verified, but it is
//! still treated strictly: an archive name never leaves the base URL, a digest
//! is exactly 64 hex digits, and a release must name one version.

use std::fmt;

use super::verify::{VerifyError, normalize_digest};

/// Platforms with a release archive.
pub const PLATFORMS: [&str; 4] = [
    "linux-x86_64",
    "windows-x86_64",
    "macos-arm64",
    "macos-x86_64",
];

const ARCHIVE_PREFIX: &str = "lokmagame-";

/// The platform this binary was built for, if it ships an archive.
pub fn current_platform() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("linux-x86_64")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("windows-x86_64")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("macos-arm64")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("macos-x86_64")
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    /// The manifest is not valid UTF-8 text.
    NotText,
    /// A line is neither blank nor `<sha256>  <name>`.
    BadLine { line: usize },
    /// The digest of an entry is not a SHA-256 hex digest.
    BadDigest { line: usize, reason: VerifyError },
    /// The same file name is listed twice.
    DuplicateName(String),
    /// No archive for this platform.
    NoArchive { platform: String },
    /// More than one archive for this platform.
    AmbiguousArchive { platform: String },
    /// The version in the archive name is not `major.minor.patch`.
    BadVersion(String),
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotText => write!(f, "the manifest is not text"),
            Self::BadLine { line } => write!(f, "manifest line {line} is malformed"),
            Self::BadDigest { line, reason } => write!(f, "manifest line {line}: {reason}"),
            Self::DuplicateName(name) => write!(f, "manifest lists {name} twice"),
            Self::NoArchive { platform } => {
                write!(f, "the release has no archive for {platform}")
            }
            Self::AmbiguousArchive { platform } => {
                write!(f, "the release has several archives for {platform}")
            }
            Self::BadVersion(version) => write!(f, "not a release version: {version:?}"),
        }
    }
}

impl std::error::Error for ManifestError {}

/// One line of the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Lower-case hex SHA-256.
    pub sha256: String,
    pub name: String,
}

/// The archive picked for this platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Archive {
    pub version: Version,
    pub name: String,
    /// Lower-case hex SHA-256.
    pub sha256: String,
}

/// `major.minor.patch`, numbers only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    pub fn parse(text: &str) -> Result<Self, ManifestError> {
        let bad = || ManifestError::BadVersion(text.chars().take(40).collect());
        let mut parts = text.split('.');
        let mut next = || -> Result<u64, ManifestError> {
            let part = parts.next().ok_or_else(bad)?;
            // Digits only: no sign, no `v`, no pre-release suffix.
            if part.is_empty() || part.len() > 9 || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad());
            }
            part.parse().map_err(|_| bad())
        };
        let version = Self {
            major: next()?,
            minor: next()?,
            patch: next()?,
        };
        if parts.next().is_some() {
            return Err(bad());
        }
        Ok(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Parses `sha256sum` output: `<64 hex>  <name>` or `<64 hex> *<name>` (binary
/// mode). Blank lines are skipped.
pub fn parse_manifest(bytes: &[u8]) -> Result<Vec<Entry>, ManifestError> {
    let text = std::str::from_utf8(bytes).map_err(|_| ManifestError::NotText)?;
    let mut entries: Vec<Entry> = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        let raw = raw.trim_end_matches('\r');
        if raw.trim().is_empty() {
            continue;
        }
        let (digest, rest) = raw
            .split_once(char::is_whitespace)
            .ok_or(ManifestError::BadLine { line })?;
        // `sha256sum` separates with a space and a mode character.
        let name = rest
            .strip_prefix(' ')
            .or_else(|| rest.strip_prefix('*'))
            .ok_or(ManifestError::BadLine { line })?;
        if name.is_empty() || name.trim() != name {
            return Err(ManifestError::BadLine { line });
        }
        let sha256 =
            normalize_digest(digest).map_err(|reason| ManifestError::BadDigest { line, reason })?;
        if entries.iter().any(|entry| entry.name == name) {
            return Err(ManifestError::DuplicateName(name.to_owned()));
        }
        entries.push(Entry {
            sha256,
            name: name.to_owned(),
        });
    }
    Ok(entries)
}

/// A name that is safe to append to the base URL: letters, digits, `.`, `_`,
/// `-`, not starting with a dot.
pub fn is_plain_file_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Picks `lokmagame-<version>-<platform>.<ext>` for `platform`.
///
/// Entries that do not look like an archive (other files, odd names) are
/// ignored; two archives for the platform, or none, are errors.
pub fn select_archive(entries: &[Entry], platform: &str) -> Result<Archive, ManifestError> {
    let marker = format!("-{platform}.");
    let mut found: Option<Archive> = None;
    for entry in entries {
        if !is_plain_file_name(&entry.name) {
            continue;
        }
        let Some(stem) = entry.name.strip_prefix(ARCHIVE_PREFIX) else {
            continue;
        };
        let Some((version, extension)) = stem.split_once(&marker) else {
            continue;
        };
        if extension.is_empty() {
            continue;
        }
        let archive = Archive {
            version: Version::parse(version)?,
            name: entry.name.clone(),
            sha256: entry.sha256.clone(),
        };
        if found.replace(archive).is_some() {
            return Err(ManifestError::AmbiguousArchive {
                platform: platform.to_owned(),
            });
        }
    }
    found.ok_or_else(|| ManifestError::NoArchive {
        platform: platform.to_owned(),
    })
}

/// Only a strictly newer version counts as an update.
pub fn is_newer(candidate: Version, current: Version) -> bool {
    candidate > current
}
