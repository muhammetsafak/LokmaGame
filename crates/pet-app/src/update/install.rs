//! Installing a verified release in place, and handing over to it (ADR-015).
//!
//! The pipeline is: download the archive (size limit) -> check its SHA-256
//! against the digest from the signed manifest -> read it, extracting **only**
//! the files the installer knows about into a staging path next to the
//! installed program -> swap the staging path in. Nothing the archive says can
//! reach outside the staging path: every entry name is validated, links are
//! never extracted, and sizes are capped. Until the swap, the installed program
//! is untouched, so every failure before it leaves the installation as it was.
//!
//! The swap is per platform (see [`SwapStrategy`]):
//!
//! * Windows: the running `.exe` cannot be overwritten but can be renamed, so it
//!   becomes `lokmagame.exe.old` and the new file takes its name. The `.old`
//!   file stays until a later start can delete it ([`cleanup_leftovers`]).
//! * Linux: a temporary file in the same directory is renamed over the program
//!   (atomic; the running process keeps its old inode).
//! * macOS: the whole `LokmaGame.app` bundle is extracted to a sibling
//!   directory and swapped for the old bundle, so the ad-hoc code signature and
//!   `Info.plist` come from the archive.
//!
//! Where the program cannot be replaced (a read-only location) nothing is tried
//! and the error is [`InstallError::NotWritable`].
//!
//! # Restarting
//!
//! After the swap the caller closes the app and starts the new binary with
//! [`hand_over`]. The order matters: the new process takes the single-instance
//! lock (`instance_lock.rs`), so the old one must have dropped it first —
//! `hand_over` takes whatever holds the lock (the `Runtime`) by value, drops it
//! and only then spawns.
//!
//! The [`InstallTarget`] must be worked out **before** the swap
//! ([`InstallTarget::for_running_executable`] at start-up): on Windows a
//! renamed running executable reports its new `.old` path, and on Linux a
//! replaced one reports `... (deleted)`.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use flate2::read::GzDecoder;

use super::check::Release;
use super::transport::{Transport, TransportError};
use super::verify::{self, VerifyError};

/// Largest archive that is downloaded (release archives are a few MiB).
pub const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
/// Largest single file taken out of an archive.
const MAX_ENTRY_BYTES: u64 = 128 * 1024 * 1024;
/// Largest total of everything taken out of an archive.
const MAX_EXTRACTED_BYTES: u64 = 256 * 1024 * 1024;
/// Most entries an archive may list (a release has a handful).
const MAX_ENTRIES: usize = 4096;
/// Most bytes read out of a gzip stream, wanted or not (decompression bomb).
const MAX_TAR_STREAM_BYTES: u64 = 512 * 1024 * 1024;

/// `<target>.new-<pid>`: a staging path (see `InstallTarget::staging_path`).
const STAGING_SUFFIX: &str = "new-";
/// Another process's staging path younger than this is left alone by
/// [`cleanup_leftovers`]: it may be an installation in progress.
const STALE_STAGING_AGE: Duration = Duration::from_secs(10 * 60);

const BUNDLE_NAME: &str = "LokmaGame.app";
const BUNDLE_BINARY: &str = "Contents/MacOS/lokmagame";
const BUNDLE_PLIST: &str = "Contents/Info.plist";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum InstallError {
    /// The directory the program lives in cannot be written to; nothing was
    /// downloaded or changed.
    NotWritable {
        dir: PathBuf,
        source: io::Error,
    },
    Download(TransportError),
    /// The archive does not hash to the digest in the signed manifest.
    Verify(VerifyError),
    /// The archive is neither `.zip` nor `.tar.gz`.
    UnsupportedArchive(String),
    /// The running program is not where this platform's layout expects it
    /// (for example a macOS binary outside a `.app` bundle).
    UnsupportedLocation(String),
    /// The archive cannot be read (damaged, encrypted, unknown compression).
    Archive(String),
    /// An entry name escapes the release directory, is a link where a file is
    /// installed, or appears twice.
    UnsafeEntry(String),
    /// An entry lies outside the release directory the archive is named after.
    UnexpectedEntry(String),
    /// The archive lacks a file the installation needs.
    MissingEntry(String),
    /// A size or entry-count limit was exceeded.
    TooLarge(&'static str),
    /// The app is closing; the swap was not started.
    Cancelled,
    /// A step of the swap failed **and** putting the previous version back
    /// failed too: the program is not at its place. The previous version is
    /// at `aside`.
    RestoreFailed {
        action: &'static str,
        aside: PathBuf,
        target: PathBuf,
        source: io::Error,
        restore: io::Error,
    },
    Io {
        action: &'static str,
        source: io::Error,
    },
}

impl InstallError {
    /// A short stable code for machine readers (`--update`).
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotWritable { .. } => "not_writable",
            Self::Download(TransportError::TooLarge { .. }) => "download_too_large",
            Self::Download(_) => "download_failed",
            Self::Verify(VerifyError::HashMismatch { .. }) => "hash_mismatch",
            Self::Verify(_) => "verify_failed",
            Self::UnsupportedArchive(_) => "unsupported_archive",
            Self::UnsupportedLocation(_) => "unsupported_install_location",
            Self::Archive(_) => "archive_invalid",
            Self::UnsafeEntry(_) => "unsafe_archive_entry",
            Self::UnexpectedEntry(_) => "unexpected_archive_entry",
            Self::MissingEntry(_) => "archive_incomplete",
            Self::TooLarge(_) => "archive_too_large",
            Self::Cancelled => "cancelled",
            Self::RestoreFailed { .. } => "restore_failed",
            Self::Io { .. } => "install_failed",
        }
    }

    pub fn is_not_writable(&self) -> bool {
        matches!(self, Self::NotWritable { .. })
    }
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotWritable { dir, source } => {
                write!(f, "cannot write to {}: {source}", dir.display())
            }
            Self::Download(err) => write!(f, "cannot download the archive: {err}"),
            Self::Verify(err) => write!(f, "{err}"),
            Self::UnsupportedArchive(name) => write!(f, "unsupported archive type: {name}"),
            Self::UnsupportedLocation(why) => write!(f, "cannot update this installation: {why}"),
            Self::Archive(why) => write!(f, "the archive cannot be read: {why}"),
            Self::UnsafeEntry(name) => write!(f, "unsafe archive entry: {name:?}"),
            Self::UnexpectedEntry(name) => write!(f, "unexpected archive entry: {name:?}"),
            Self::MissingEntry(name) => write!(f, "the archive lacks {name}"),
            Self::TooLarge(what) => write!(f, "the archive is too large ({what})"),
            Self::Cancelled => write!(f, "the installation was cancelled"),
            Self::RestoreFailed {
                action,
                aside,
                target,
                source,
                restore,
            } => write!(
                f,
                "cannot {action}: {source}; putting the previous version back failed too \
                 ({restore}): it is at {}, rename it to {} by hand",
                aside.display(),
                target.display()
            ),
            Self::Io { action, source } => write!(f, "cannot {action}: {source}"),
        }
    }
}

impl std::error::Error for InstallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotWritable { source, .. }
            | Self::Io { source, .. }
            | Self::RestoreFailed { source, .. } => Some(source),
            Self::Download(err) => Some(err),
            Self::Verify(err) => Some(err),
            _ => None,
        }
    }
}

fn io_error(action: &'static str) -> impl FnOnce(io::Error) -> InstallError {
    move |source| InstallError::Io { action, source }
}

// ---------------------------------------------------------------------------
// Where the program lives
// ---------------------------------------------------------------------------

/// What gets replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallTarget {
    /// One executable file (Windows, Linux).
    Binary(PathBuf),
    /// A `LokmaGame.app` bundle directory (macOS).
    Bundle(PathBuf),
}

impl InstallTarget {
    /// The target for the running program. Call it **before** installing (see
    /// the module docs).
    pub fn for_running_executable() -> Result<Self, InstallError> {
        let exe = std::env::current_exe().map_err(io_error("find the running executable"))?;
        Self::from_executable(&exe, cfg!(target_os = "macos"))
    }

    /// `exe` is the program's path; with `bundle_layout` it must be the inner
    /// binary of a `.app` bundle (`X.app/Contents/MacOS/<name>`).
    pub fn from_executable(exe: &Path, bundle_layout: bool) -> Result<Self, InstallError> {
        if !bundle_layout {
            return Ok(Self::Binary(exe.to_path_buf()));
        }
        let bundle = exe
            .parent() // MacOS
            .and_then(Path::parent) // Contents
            .and_then(Path::parent) // X.app
            .filter(|bundle| bundle.extension().is_some_and(|ext| ext == "app"));
        match bundle {
            Some(bundle) => Ok(Self::Bundle(bundle.to_path_buf())),
            None => Err(InstallError::UnsupportedLocation(format!(
                "{} is not inside a .app bundle",
                exe.display()
            ))),
        }
    }

    /// The file or directory that is replaced.
    pub fn path(&self) -> &Path {
        match self {
            Self::Binary(path) | Self::Bundle(path) => path,
        }
    }

    /// The directory that must be writable.
    fn parent_dir(&self) -> &Path {
        self.path()
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    }

    /// The file started by [`Relaunch::for_target`].
    fn program(&self) -> PathBuf {
        match self {
            Self::Binary(path) => path.clone(),
            Self::Bundle(bundle) => bundle.join(BUNDLE_BINARY),
        }
    }

    /// The previous version while a swap is under way / afterwards.
    fn aside_path(&self) -> PathBuf {
        suffixed(self.path(), "old")
    }

    /// Where this process prepares the new version. The name carries the
    /// process id: two processes installing at once (the window and a
    /// `--update` in a terminal) must not share, delete or commit each other's
    /// half-written files.
    fn staging_path(&self) -> PathBuf {
        suffixed(
            self.path(),
            &format!("{STAGING_SUFFIX}{}", std::process::id()),
        )
    }
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.file_name().unwrap_or_default().to_owned();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

/// Proves the directory can be written by creating and removing a file in it.
/// Nothing else is touched.
fn ensure_writable(target: &InstallTarget) -> Result<(), InstallError> {
    let dir = target.parent_dir();
    let probe = dir.join(format!(".lokmagame-write-probe-{}", std::process::id()));
    let result = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .map(|file| {
            drop(file);
            let _ = fs::remove_file(&probe);
        });
    result.map_err(|source| InstallError::NotWritable {
        dir: dir.to_path_buf(),
        source,
    })
}

// ---------------------------------------------------------------------------
// Download and stage
// ---------------------------------------------------------------------------

/// How the new file takes the old one's place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapStrategy {
    /// Rename the old file to `<name>.old`, then the new one to `<name>`
    /// (Windows: a running `.exe` can be renamed, not replaced).
    RenameAside,
    /// Rename the new file over the old one in one step (Unix).
    ReplaceInPlace,
}

impl SwapStrategy {
    pub fn native() -> Self {
        if cfg!(windows) {
            Self::RenameAside
        } else {
            Self::ReplaceInPlace
        }
    }
}

/// A verified, fully extracted update waiting for [`Staged::commit`]. Dropping
/// it without committing removes the staging files.
#[derive(Debug)]
pub struct Staged {
    target: InstallTarget,
    staging: Staging,
}

/// Downloads `release`, verifies it and extracts it next to `target`. The
/// installed program is not touched; call [`Staged::commit`] for that.
pub fn stage(
    transport: &dyn Transport,
    release: &Release,
    platform: &str,
    target: &InstallTarget,
) -> Result<Staged, InstallError> {
    // Cheapest checks first: no download for an install that cannot work.
    let layout = Layout::for_archive(&release.archive_name, platform, target)?;
    ensure_writable(target)?;

    let archive = transport
        .get(&release.archive_url, MAX_ARCHIVE_BYTES)
        .map_err(InstallError::Download)?;
    verify::verify_sha256(&archive, &release.sha256).map_err(InstallError::Verify)?;

    let staging = extract(&archive, &layout, target)?;
    Ok(Staged {
        target: target.clone(),
        staging,
    })
}

/// [`stage`] and [`Staged::commit`] in one go (`--update`).
pub fn download_and_install(
    transport: &dyn Transport,
    release: &Release,
    platform: &str,
    target: &InstallTarget,
    strategy: SwapStrategy,
) -> Result<(), InstallError> {
    stage(transport, release, platform, target)?.commit(strategy)
}

impl Staged {
    /// Swaps the staged version in. A failure in the middle puts the old
    /// version back.
    pub fn commit(mut self, strategy: SwapStrategy) -> Result<(), InstallError> {
        match &self.target {
            InstallTarget::Binary(_) => swap_file(&self.target, &self.staging.path, strategy)?,
            InstallTarget::Bundle(_) => swap_dir(&self.target, &self.staging.path)?,
        }
        // The staging path is the program now; do not remove it on drop.
        self.staging.armed = false;
        Ok(())
    }
}

fn swap_file(
    target: &InstallTarget,
    staging: &Path,
    strategy: SwapStrategy,
) -> Result<(), InstallError> {
    let path = target.path();
    match strategy {
        SwapStrategy::ReplaceInPlace => {
            fs::rename(staging, path).map_err(io_error("replace the program"))
        }
        SwapStrategy::RenameAside => {
            let aside = target.aside_path();
            remove_path(&aside).map_err(io_error("remove the previous .old file"))?;
            fs::rename(path, &aside).map_err(io_error("move the running program aside"))?;
            if let Err(source) = fs::rename(staging, path) {
                return Err(put_back(
                    "put the new program in place",
                    source,
                    &aside,
                    path,
                ));
            }
            Ok(())
        }
    }
}

fn swap_dir(target: &InstallTarget, staging: &Path) -> Result<(), InstallError> {
    let path = target.path();
    let aside = target.aside_path();
    remove_path(&aside).map_err(io_error("remove the previous bundle"))?;
    fs::rename(path, &aside).map_err(io_error("move the running bundle aside"))?;
    if let Err(source) = fs::rename(staging, path) {
        return Err(put_back(
            "put the new bundle in place",
            source,
            &aside,
            path,
        ));
    }
    // The old bundle is no longer needed; a failure only leaves it for the
    // next start's cleanup.
    let _ = remove_path(&aside);
    Ok(())
}

/// A swap step failed after the old version was moved aside: move it back so
/// the app still starts. If that fails too, say where the old version is.
fn put_back(action: &'static str, source: io::Error, aside: &Path, target: &Path) -> InstallError {
    match fs::rename(aside, target) {
        Ok(()) => InstallError::Io { action, source },
        Err(restore) => InstallError::RestoreFailed {
            action,
            aside: aside.to_path_buf(),
            target: target.to_path_buf(),
            source,
            restore,
        },
    }
}

/// Removes a file or directory (not following links); a missing path is fine.
fn remove_path(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// A path that is removed when dropped, unless disarmed.
#[derive(Debug)]
struct Staging {
    path: PathBuf,
    armed: bool,
}

impl Staging {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if self.armed {
            let _ = remove_path(&self.path);
        }
    }
}

// ---------------------------------------------------------------------------
// Reading the archive
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Zip,
    TarGz,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Wanted {
    /// One file inside the release directory.
    File(&'static str),
    /// The `LokmaGame.app` directory tree inside the release directory.
    Bundle,
}

#[derive(Debug)]
struct Layout {
    format: Format,
    /// The release directory every entry lives in: the archive name without
    /// its extension (`lokmagame-0.2.0-windows-x86_64`).
    top: String,
    wanted: Wanted,
}

impl Layout {
    fn for_archive(
        archive_name: &str,
        platform: &str,
        target: &InstallTarget,
    ) -> Result<Self, InstallError> {
        let (format, top) = if let Some(top) = archive_name.strip_suffix(".zip") {
            (Format::Zip, top)
        } else if let Some(top) = archive_name.strip_suffix(".tar.gz") {
            (Format::TarGz, top)
        } else {
            return Err(InstallError::UnsupportedArchive(archive_name.to_owned()));
        };
        let wanted = if platform.starts_with("windows") {
            Wanted::File("lokmagame.exe")
        } else if platform.starts_with("linux") {
            Wanted::File("lokmagame")
        } else if platform.starts_with("macos") {
            Wanted::Bundle
        } else {
            return Err(InstallError::UnsupportedLocation(format!(
                "no install layout for {platform}"
            )));
        };
        match (&wanted, target) {
            (Wanted::File(_), InstallTarget::Binary(_))
            | (Wanted::Bundle, InstallTarget::Bundle(_)) => {}
            _ => {
                return Err(InstallError::UnsupportedLocation(format!(
                    "the install target does not match the {platform} layout"
                )));
            }
        }
        Ok(Self {
            format,
            top: top.to_owned(),
            wanted,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File,
    Dir,
    /// A symlink, hard link, device, ...
    Other,
    /// Archive bookkeeping that is not an entry (tar's pax global header).
    Skip,
}

struct Entry {
    name: String,
    kind: EntryKind,
    /// Unix permission bits when the archive carries them.
    mode: Option<u32>,
}

/// Splits an entry name into safe components. Backslashes count as separators
/// (some Windows archivers write them), so `..\x` is as rejected as `../x`.
fn safe_components(raw: &str) -> Result<Vec<String>, InstallError> {
    let unsafe_entry = || InstallError::UnsafeEntry(raw.chars().take(200).collect());
    if raw.is_empty() || raw.contains('\0') {
        return Err(unsafe_entry());
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(unsafe_entry());
    }
    let trimmed = normalized.strip_suffix('/').unwrap_or(&normalized);
    let mut parts = Vec::new();
    for part in trimmed.split('/') {
        // `:` rules out drive letters and NTFS alternate data streams.
        if part.is_empty() || part == "." || part == ".." || part.contains(':') {
            return Err(unsafe_entry());
        }
        parts.push(part.to_owned());
    }
    Ok(parts)
}

fn extract(
    archive: &[u8],
    layout: &Layout,
    target: &InstallTarget,
) -> Result<Staging, InstallError> {
    let staging_path = target.staging_path();
    remove_path(&staging_path).map_err(io_error("clear an old staging path"))?;
    let mut extractor = Extractor::new(layout, Staging::new(staging_path))?;
    match layout.format {
        Format::Zip => walk_zip(archive, &mut |entry, data| extractor.accept(entry, data))?,
        Format::TarGz => walk_tar_gz(archive, &mut |entry, data| extractor.accept(entry, data))?,
    }
    extractor.finish()
}

type Visit<'a> = dyn FnMut(Entry, &mut dyn Read) -> Result<(), InstallError> + 'a;

fn walk_zip(bytes: &[u8], visit: &mut Visit<'_>) -> Result<(), InstallError> {
    let archive_error = |err: zip::result::ZipError| InstallError::Archive(err.to_string());
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(archive_error)?;
    if archive.len() > MAX_ENTRIES {
        return Err(InstallError::TooLarge("too many entries"));
    }
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).map_err(archive_error)?;
        let kind = if file.is_dir() {
            EntryKind::Dir
        } else if file.is_symlink() {
            EntryKind::Other
        } else {
            EntryKind::File
        };
        let entry = Entry {
            name: file.name().map_err(archive_error)?.into_owned(),
            kind,
            mode: file.unix_mode(),
        };
        visit(entry, &mut file)?;
    }
    Ok(())
}

fn walk_tar_gz(bytes: &[u8], visit: &mut Visit<'_>) -> Result<(), InstallError> {
    let archive_error = |err: io::Error| InstallError::Archive(err.to_string());
    let stream = GzDecoder::new(bytes).take(MAX_TAR_STREAM_BYTES);
    let mut archive = tar::Archive::new(stream);
    let mut count = 0_usize;
    for entry in archive.entries().map_err(archive_error)? {
        let mut entry = entry.map_err(archive_error)?;
        count += 1;
        if count > MAX_ENTRIES {
            return Err(InstallError::TooLarge("too many entries"));
        }
        let entry_type = entry.header().entry_type();
        let kind = if entry_type.is_file() {
            EntryKind::File
        } else if entry_type.is_dir() {
            EntryKind::Dir
        } else if entry_type.is_pax_global_extensions() {
            EntryKind::Skip
        } else {
            EntryKind::Other
        };
        let name = String::from_utf8(entry.path_bytes().into_owned())
            .map_err(|_| InstallError::Archive("an entry name is not valid UTF-8".to_owned()))?;
        let mode = entry.header().mode().ok();
        visit(Entry { name, kind, mode }, &mut entry as &mut dyn Read)?;
    }
    Ok(())
}

struct Extractor<'a> {
    layout: &'a Layout,
    staging: Staging,
    /// Wanted files already extracted (a name twice is refused).
    seen: HashSet<String>,
    entries: usize,
    remaining_bytes: u64,
}

impl<'a> Extractor<'a> {
    fn new(layout: &'a Layout, staging: Staging) -> Result<Self, InstallError> {
        if layout.wanted == Wanted::Bundle {
            fs::create_dir(&staging.path).map_err(io_error("create the staging directory"))?;
        }
        Ok(Self {
            layout,
            staging,
            seen: HashSet::new(),
            entries: 0,
            remaining_bytes: MAX_EXTRACTED_BYTES,
        })
    }

    fn accept(&mut self, entry: Entry, data: &mut dyn Read) -> Result<(), InstallError> {
        if entry.kind == EntryKind::Skip {
            return Ok(());
        }
        self.entries += 1;
        if self.entries > MAX_ENTRIES {
            return Err(InstallError::TooLarge("too many entries"));
        }
        // Every entry is checked, wanted or not: a name that tries to escape
        // makes the archive untrustworthy as a whole.
        let parts = safe_components(&entry.name)?;
        if parts[0] != self.layout.top {
            return Err(InstallError::UnexpectedEntry(
                entry.name.chars().take(200).collect(),
            ));
        }
        let layout = self.layout;
        match &layout.wanted {
            Wanted::File(name) => {
                if parts.len() == 2 && parts[1] == *name {
                    self.take_file(&parts[1..], &entry, data, self.staging.path.clone(), true)?;
                }
            }
            Wanted::Bundle => {
                if parts.len() > 2 && parts[1] == BUNDLE_NAME {
                    let relative = &parts[2..];
                    let destination = relative
                        .iter()
                        .fold(self.staging.path.clone(), |path, part| path.join(part));
                    match entry.kind {
                        EntryKind::Dir => {
                            fs::create_dir_all(&destination)
                                .map_err(io_error("create a bundle directory"))?;
                        }
                        _ => self.take_file(relative, &entry, data, destination, false)?,
                    }
                }
            }
        }
        Ok(())
    }

    /// Writes one wanted file. `single` is the lone-binary layout, where the
    /// staging path itself is the file.
    fn take_file(
        &mut self,
        relative: &[String],
        entry: &Entry,
        data: &mut dyn Read,
        destination: PathBuf,
        single: bool,
    ) -> Result<(), InstallError> {
        if entry.kind != EntryKind::File {
            return Err(InstallError::UnsafeEntry(entry.name.clone()));
        }
        if !self.seen.insert(relative.join("/")) {
            return Err(InstallError::UnsafeEntry(format!(
                "{} (listed twice)",
                entry.name
            )));
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(io_error("create a bundle directory"))?;
        }
        let executable = single || relative.join("/").starts_with("Contents/MacOS/");
        let mut file = create_file(&destination, entry.mode, executable)?;
        copy_limited(data, &mut file, &mut self.remaining_bytes)?;
        file.sync_all().map_err(io_error("flush a file"))?;
        Ok(())
    }

    fn finish(self) -> Result<Staging, InstallError> {
        match &self.layout.wanted {
            Wanted::File(name) => {
                if !self.seen.contains(*name) {
                    return Err(InstallError::MissingEntry((*name).to_owned()));
                }
            }
            Wanted::Bundle => {
                for required in [BUNDLE_BINARY, BUNDLE_PLIST] {
                    if !self.seen.contains(required) {
                        return Err(InstallError::MissingEntry(format!(
                            "{BUNDLE_NAME}/{required}"
                        )));
                    }
                }
            }
        }
        Ok(self.staging)
    }
}

/// Creates a new file (never overwrites). Unix permissions: the archive's
/// bits, or `0o644`; programs always get `0o755`.
#[cfg_attr(not(unix), allow(unused_variables))]
fn create_file(path: &Path, mode: Option<u32>, executable: bool) -> Result<File, InstallError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let bits = if executable {
            0o755
        } else {
            mode.map_or(0o644, |mode| mode & 0o755) | 0o644
        };
        options.mode(bits);
    }
    options.open(path).map_err(io_error("create a file"))
}

/// Copies `reader` into `writer`, at most [`MAX_ENTRY_BYTES`] and what is left
/// of the total `budget`. A read error is the archive's fault, a write error
/// the disk's.
fn copy_limited(
    reader: &mut dyn Read,
    writer: &mut File,
    budget: &mut u64,
) -> Result<(), InstallError> {
    let allowed = (*budget).min(MAX_ENTRY_BYTES);
    let mut buffer = [0_u8; 64 * 1024];
    let mut written = 0_u64;
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(InstallError::Archive(err.to_string())),
        };
        written += count as u64;
        if written > allowed {
            return Err(InstallError::TooLarge("a file is too big"));
        }
        writer
            .write_all(&buffer[..count])
            .map_err(io_error("write a file"))?;
    }
    *budget -= written;
    Ok(())
}

// ---------------------------------------------------------------------------
// Leftovers
// ---------------------------------------------------------------------------

/// What [`cleanup_leftovers`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleanup {
    pub removed: Vec<PathBuf>,
    /// Leftovers that could not be removed yet (on Windows the previous
    /// version is locked while its process is still exiting).
    pub remaining: Vec<PathBuf>,
}

/// Staging paths of other processes that were last touched long ago: an
/// installation that died half way. A fresh one may be a live installation
/// (the window and a terminal `--update` at once) and is not touched.
fn abandoned_staging_paths(target: &InstallTarget) -> Vec<PathBuf> {
    let path = target.path();
    let Some(name) = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return Vec::new();
    };
    let prefix = format!("{name}.{STAGING_SUFFIX}");
    let own = target.staging_path();
    let Ok(entries) = fs::read_dir(target.parent_dir()) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .filter(|candidate| *candidate != own)
        .filter(|candidate| {
            fs::symlink_metadata(candidate)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= STALE_STAGING_AGE)
        })
        .collect()
}

/// Removes what an earlier update left next to the program: the previous
/// version (`.old`) and staging paths abandoned by an installation that died
/// (`.new-<pid>`, once they are old enough not to be a live installation).
/// Never fails; whatever cannot be removed is reported in `remaining`.
pub fn cleanup_leftovers(target: &InstallTarget) -> Cleanup {
    let mut report = Cleanup {
        removed: Vec::new(),
        remaining: Vec::new(),
    };
    let mut candidates = vec![target.aside_path(), target.staging_path()];
    candidates.extend(abandoned_staging_paths(target));
    for path in candidates {
        if fs::symlink_metadata(&path).is_err() {
            continue;
        }
        match remove_path(&path) {
            Ok(()) => report.removed.push(path),
            Err(_) => report.remaining.push(path),
        }
    }
    report
}

/// [`cleanup_leftovers`] once now and, when something is still locked (the
/// old process may be exiting right now, after a restart), a few more times in
/// the background. No network, no settings: this is local housekeeping.
pub fn cleanup_leftovers_in_background(target: InstallTarget) {
    if cleanup_leftovers(&target).remaining.is_empty() {
        return;
    }
    let _ = thread::Builder::new()
        .name("update-cleanup".into())
        .spawn(move || {
            for _ in 0..5 {
                thread::sleep(Duration::from_secs(2));
                if cleanup_leftovers(&target).remaining.is_empty() {
                    return;
                }
            }
        });
}

// ---------------------------------------------------------------------------
// Handing over to the new binary
// ---------------------------------------------------------------------------

/// A process to start after the update: the new program, detached from this
/// one (no inherited terminal, own process group).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relaunch {
    program: PathBuf,
    args: Vec<OsString>,
    envs: Vec<(OsString, OsString)>,
}

impl Relaunch {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            envs: Vec::new(),
        }
    }

    /// Starts the installed program the plain way (the window).
    pub fn for_target(target: &InstallTarget) -> Self {
        Self::new(target.program())
    }

    #[must_use]
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    #[must_use]
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.envs.push((key.into(), value.into()));
        self
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Starts the process and does not wait for it.
    pub fn spawn(&self) -> io::Result<Child> {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .envs(self.envs.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
        command.spawn()
    }
}

/// Releases whatever holds the single-instance lock, **then** starts the new
/// program. Pass the `Runtime` (dropping it stops the sensors, saves and stops
/// the engine, and releases the lock last) or, in a test, the `InstanceLock`.
///
/// The order is the point: started first, the new process would find the lock
/// taken and exit with "another instance is already running".
pub fn hand_over<H>(lock_holder: H, relaunch: &Relaunch) -> io::Result<Child> {
    drop(lock_holder);
    relaunch.spawn()
}
