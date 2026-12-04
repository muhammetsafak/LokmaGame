//! Crash-safe JSON state files (`pet.json`, `cursors.json`).
//!
//! * Writes are atomic: a temporary file is written, synced and renamed over
//!   the target, so a crash never leaves a half-written file behind.
//! * Before a save replaces a valid file, that file is kept as `<name>.bak`.
//! * A corrupt file is always kept as `<name>.corrupt-<ts>` (a later save must
//!   not destroy the evidence). It falls back to `.bak`; if that is unusable
//!   too, the caller starts fresh. State is never reset silently:
//!   [`LoadSource`] tells the caller what happened.
//! * Every document carries `schema_version`. A file written by a newer
//!   version is never overwritten: the store turns read-only for it.

use std::fmt;
use std::fs;
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use pet_core::{NEED_SCALE, PetState, Rules};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum StoreError {
    Io {
        context: &'static str,
        source: io::Error,
    },
    /// The document failed validation and was not written.
    Invalid(String),
    Serialize(serde_json::Error),
    /// A newer-version file is on disk; saving would destroy it.
    ReadOnly,
}

impl StoreError {
    fn io(context: &'static str) -> impl FnOnce(io::Error) -> Self {
        move |source| Self::Io { context, source }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::Invalid(reason) => write!(f, "refusing to save invalid state: {reason}"),
            Self::Serialize(err) => write!(f, "cannot serialize state: {err}"),
            Self::ReadOnly => write!(
                f,
                "the state file was written by a newer version; it is left untouched"
            ),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Serialize(err) => Some(err),
            Self::Invalid(_) | Self::ReadOnly => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Generic store
// ---------------------------------------------------------------------------

/// A versioned document that lives in one JSON file.
pub trait Document: Serialize + DeserializeOwned {
    /// The version this build reads and writes.
    const SCHEMA_VERSION: u32;

    /// The version stored in this value (must equal `SCHEMA_VERSION` to be
    /// saved).
    fn schema_version(&self) -> u32;

    /// Range checks run on load and before every save.
    fn validate(&self) -> Result<(), String> {
        Ok(())
    }

    /// Upgrades a raw document older than `SCHEMA_VERSION` one or more steps.
    /// The default has no migrations, so older files count as unusable.
    fn migrate(raw: Value, from: u32) -> Result<Value, String> {
        let _ = raw;
        Err(format!("no migration from schema version {from}"))
    }
}

/// Where a loaded document came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadSource {
    /// Read from the main file.
    Primary,
    /// Nothing was on disk; the default was used.
    Missing,
    /// The main file was older and was migrated; the original is kept as
    /// `<name>.v<from>.bak`.
    Migrated { from: u32 },
    /// The main file was unusable (or gone); the `.bak` was used. An unusable
    /// (not a missing) main file is kept as `<name>.corrupt-<ts>`.
    Backup { reason: String },
    /// Main file and `.bak` were both unusable; the default was used. The
    /// broken main file, if any, is kept at `corrupt_copy`.
    Reset {
        reason: String,
        corrupt_copy: Option<PathBuf>,
    },
    /// A file from a newer schema version is on disk. It was not touched, the
    /// default was used and the store refuses to save.
    FutureVersion { found: u64 },
}

#[derive(Debug)]
pub struct Loaded<T> {
    pub document: T,
    pub source: LoadSource,
}

/// Atomic, backed-up, self-healing storage for one document type.
#[derive(Debug)]
pub struct JsonStore<T> {
    path: PathBuf,
    read_only: bool,
    _document: PhantomData<fn() -> T>,
}

enum Parsed<T> {
    Current(T),
    Migrated { document: T, from: u32 },
    Future(u64),
    Bad(String),
}

impl<T: Document> JsonStore<T> {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            read_only: false,
            _document: PhantomData,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `true` after loading a file from a newer version.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn sibling(&self, suffix: &str) -> PathBuf {
        let mut name = self.path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    }

    /// The previous valid copy.
    pub fn backup_path(&self) -> PathBuf {
        self.sibling(".bak")
    }

    /// Loads the document, recovering from damage. `now_unix_ms` only names
    /// quarantined files; `default` builds the fresh document.
    pub fn load(
        &mut self,
        now_unix_ms: i64,
        default: impl FnOnce() -> T,
    ) -> Result<Loaded<T>, StoreError> {
        let primary =
            read_optional(&self.path).map_err(StoreError::io("cannot read state file"))?;
        let reason = match primary.as_deref().map(parse::<T>) {
            Some(Parsed::Current(document)) => {
                return Ok(Loaded {
                    document,
                    source: LoadSource::Primary,
                });
            }
            Some(Parsed::Migrated { document, from }) => {
                let copy = self.sibling(&format!(".v{from}.bak"));
                let bytes = primary.as_deref().unwrap_or_default();
                write_atomic(&copy, bytes)
                    .map_err(StoreError::io("cannot keep the pre-migration copy"))?;
                return Ok(Loaded {
                    document,
                    source: LoadSource::Migrated { from },
                });
            }
            Some(Parsed::Future(found)) => return Ok(self.future(found, default)),
            Some(Parsed::Bad(reason)) => reason,
            None => "file is missing".to_owned(),
        };

        // Main file missing or unusable: try the backup.
        let backup =
            read_optional(&self.backup_path()).map_err(StoreError::io("cannot read backup"))?;
        match backup.as_deref().map(parse::<T>) {
            Some(Parsed::Current(document) | Parsed::Migrated { document, .. }) => {
                // Keep the broken main file: the next save would replace it.
                if let Some(bytes) = primary.as_deref() {
                    self.keep_broken_copy(now_unix_ms, bytes)?;
                }
                return Ok(Loaded {
                    document,
                    source: LoadSource::Backup { reason },
                });
            }
            Some(Parsed::Future(found)) => return Ok(self.future(found, default)),
            Some(Parsed::Bad(_)) | None => {}
        }

        let corrupt_copy = if primary.is_some() {
            Some(self.quarantine(now_unix_ms)?)
        } else {
            None
        };
        let source = if primary.is_none() && backup.is_none() {
            LoadSource::Missing
        } else {
            LoadSource::Reset {
                reason,
                corrupt_copy,
            }
        };
        Ok(Loaded {
            document: default(),
            source,
        })
    }

    fn future(&mut self, found: u64, default: impl FnOnce() -> T) -> Loaded<T> {
        self.read_only = true;
        Loaded {
            document: default(),
            source: LoadSource::FutureVersion { found },
        }
    }

    /// A free `<name>.corrupt-<ts>` path.
    fn corrupt_target(&self, now_unix_ms: i64) -> PathBuf {
        let ts = now_unix_ms.div_euclid(1000);
        let mut target = self.sibling(&format!(".corrupt-{ts}"));
        let mut n = 1;
        while target.exists() {
            target = self.sibling(&format!(".corrupt-{ts}-{n}"));
            n += 1;
        }
        target
    }

    /// Keeps the broken main file's `bytes` as `<name>.corrupt-<ts>` while the
    /// backup is used. Moving is preferred; if the file cannot be moved (e.g.
    /// another process holds it open) the bytes are copied instead, so a
    /// perfectly good backup never stops the app from starting. The next save
    /// replaces the main file, but the evidence is already safe.
    fn keep_broken_copy(&self, now_unix_ms: i64, bytes: &[u8]) -> Result<PathBuf, StoreError> {
        let target = self.corrupt_target(now_unix_ms);
        if fs::rename(&self.path, &target).is_ok() {
            return Ok(target);
        }
        write_atomic(&target, bytes).map_err(StoreError::io("cannot keep the corrupt file"))?;
        Ok(target)
    }

    /// Moves the unusable main file to `<name>.corrupt-<ts>`.
    fn quarantine(&self, now_unix_ms: i64) -> Result<PathBuf, StoreError> {
        let target = self.corrupt_target(now_unix_ms);
        fs::rename(&self.path, &target)
            .map_err(StoreError::io("cannot set the corrupt file aside"))?;
        Ok(target)
    }

    /// Writes the document atomically, first keeping the current file as
    /// `.bak` if (and only if) it is itself valid, so a damaged file never
    /// replaces a good backup.
    pub fn save(&self, document: &T) -> Result<(), StoreError> {
        if self.read_only {
            return Err(StoreError::ReadOnly);
        }
        if document.schema_version() != T::SCHEMA_VERSION {
            return Err(StoreError::Invalid(format!(
                "schema_version {} (expected {})",
                document.schema_version(),
                T::SCHEMA_VERSION
            )));
        }
        document.validate().map_err(StoreError::Invalid)?;
        let bytes = serde_json::to_vec_pretty(document).map_err(StoreError::Serialize)?;

        // Also guards a store that never called `load`: a newer-version file
        // on disk is never replaced.
        if let Some(current) =
            read_optional(&self.path).map_err(StoreError::io("cannot read state file"))?
        {
            match parse::<T>(&current) {
                Parsed::Future(_) => return Err(StoreError::ReadOnly),
                Parsed::Current(_) | Parsed::Migrated { .. } => {
                    write_atomic(&self.backup_path(), &current)
                        .map_err(StoreError::io("cannot write backup"))?;
                }
                Parsed::Bad(_) => {}
            }
        }
        write_atomic(&self.path, &bytes).map_err(StoreError::io("cannot write state file"))
    }
}

/// Reads a file; a missing file is `None`, every other error propagates (an
/// unreadable file must not be mistaken for a corrupt one and moved aside).
fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn parse<T: Document>(bytes: &[u8]) -> Parsed<T> {
    let raw: Value = match serde_json::from_slice(bytes) {
        Ok(raw) => raw,
        Err(err) => return Parsed::Bad(format!("invalid JSON: {err}")),
    };
    let Some(version) = raw.get("schema_version").and_then(Value::as_u64) else {
        return Parsed::Bad("missing or invalid schema_version".to_owned());
    };
    let current = u64::from(T::SCHEMA_VERSION);
    if version > current {
        return Parsed::Future(version);
    }
    if version == 0 {
        return Parsed::Bad("schema_version 0".to_owned());
    }
    // `version <= current`, which fits in u32.
    let from = u32::try_from(version).unwrap_or(T::SCHEMA_VERSION);
    let (raw, migrated) = if version < current {
        match T::migrate(raw, from) {
            Ok(raw) => (raw, true),
            Err(reason) => return Parsed::Bad(format!("migration failed: {reason}")),
        }
    } else {
        (raw, false)
    };
    let document: T = match serde_json::from_value(raw) {
        Ok(document) => document,
        Err(err) => return Parsed::Bad(format!("invalid contents: {err}")),
    };
    if document.schema_version() != T::SCHEMA_VERSION {
        return Parsed::Bad("schema_version mismatch after migration".to_owned());
    }
    if let Err(reason) = document.validate() {
        return Parsed::Bad(format!("invalid contents: {reason}"));
    }
    if migrated {
        Parsed::Migrated { document, from }
    } else {
        Parsed::Current(document)
    }
}

/// Temp file + sync + rename. `rename` replaces an existing target atomically
/// on every supported platform.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;

    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);

    let result = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
        return result;
    }
    sync_parent_dir(path);
    Ok(())
}

/// Makes the rename itself durable where the platform supports it; best
/// effort, as a failure here only widens the crash window slightly.
fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(dir) = fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = path;
}

// ---------------------------------------------------------------------------
// pet.json
// ---------------------------------------------------------------------------

/// Store for `pet.json`.
pub type PetStore = JsonStore<PetFile>;

/// `pet.json`: the game state plus where the window sits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PetFile {
    pub schema_version: u32,
    /// Wall-clock time (Unix milliseconds) the state was current as of: the
    /// moment it was last advanced. Offline time is measured from here.
    pub saved_at: i64,
    pub pet: PetRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_position: Option<WindowPosition>,
}

/// Mirror of `pet_core::PetState` (which carries no serde). Needs are in
/// `NEED_SCALE` ticks, exactly as in memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PetRecord {
    pub hunger: u64,
    pub happiness: u64,
    pub energy: u64,
    pub points: u64,
    pub xp: u64,
    pub token_remainder: u64,
    pub active_remainder_ms: u64,
    // The streak fields are optional on disk (ADR-016): a file written before
    // they existed loads with the streak at zero, `schema_version` stays 1.
    #[serde(default)]
    pub streak_ms: u64,
    #[serde(default)]
    pub away_ms: u64,
    #[serde(default)]
    pub bonus_remainder: u64,
}

/// Window position in logical pixels (the UI layer clamps it to a monitor).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowPosition {
    pub x: f32,
    pub y: f32,
}

impl PetFile {
    pub const SCHEMA_VERSION: u32 = 1;

    /// Snapshot of `state`, which must be current as of `saved_at_ms`.
    pub fn new(
        state: &PetState,
        saved_at_ms: i64,
        window_position: Option<WindowPosition>,
    ) -> Self {
        Self {
            schema_version: Self::SCHEMA_VERSION,
            saved_at: saved_at_ms,
            pet: PetRecord {
                hunger: state.hunger,
                happiness: state.happiness,
                energy: state.energy,
                points: state.points,
                xp: state.xp,
                token_remainder: state.token_remainder,
                active_remainder_ms: state.active_remainder_ms,
                streak_ms: state.streak_ms,
                away_ms: state.away_ms,
                bonus_remainder: state.bonus_remainder,
            },
            window_position,
        }
    }

    /// Rebuilds the in-memory state. Needs above the current `Rules` maximum
    /// (rules may have been tuned since the file was written) are clamped
    /// rather than rejected, so a rule change never costs the player a save.
    pub fn to_state(&self, rules: &Rules) -> PetState {
        let max = u64::from(rules.need_max) * NEED_SCALE;
        PetState {
            hunger: self.pet.hunger.min(max),
            happiness: self.pet.happiness.min(max),
            energy: self.pet.energy.min(max),
            points: self.pet.points,
            xp: self.pet.xp,
            token_remainder: self.pet.token_remainder,
            active_remainder_ms: self.pet.active_remainder_ms,
            // A saved away time at or past the break threshold means the
            // streak is already broken (the engine zeroes both together); a
            // lowered threshold or a hand-edited file must not revive it.
            streak_ms: if self.pet.away_ms >= rules.streak_break_ms {
                0
            } else {
                self.pet.streak_ms
            },
            // Clamped like the needs: a rule change (or a hand-edited file)
            // never leaves the state past the break threshold.
            away_ms: self.pet.away_ms.min(rules.streak_break_ms),
            bonus_remainder: self.pet.bonus_remainder % 100,
        }
    }
}

impl Document for PetFile {
    const SCHEMA_VERSION: u32 = PetFile::SCHEMA_VERSION;

    fn schema_version(&self) -> u32 {
        self.schema_version
    }

    fn validate(&self) -> Result<(), String> {
        if let Some(pos) = self.window_position
            && !(pos.x.is_finite() && pos.y.is_finite())
        {
            return Err("window_position is not finite".to_owned());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// cursors.json
// ---------------------------------------------------------------------------

/// Store for `cursors.json`.
pub type CursorsStore = JsonStore<CursorsFile>;

/// `cursors.json`: provider read positions. The envelope is fixed here; each
/// provider owns the shape of its own entry, kept opaque so provider changes
/// do not force a schema bump of this file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CursorsFile {
    pub schema_version: u32,
    #[serde(default)]
    pub providers: std::collections::BTreeMap<String, Value>,
}

impl CursorsFile {
    pub const SCHEMA_VERSION: u32 = 1;

    pub fn new() -> Self {
        Self {
            schema_version: Self::SCHEMA_VERSION,
            providers: std::collections::BTreeMap::new(),
        }
    }
}

impl Default for CursorsFile {
    fn default() -> Self {
        Self::new()
    }
}

impl Document for CursorsFile {
    const SCHEMA_VERSION: u32 = CursorsFile::SCHEMA_VERSION;

    fn schema_version(&self) -> u32 {
        self.schema_version
    }
}
