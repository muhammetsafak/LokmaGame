//! Where the pet keeps its files.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;

/// When set (and non-empty) this directory is used instead of the platform
/// data directory. Tests and portable setups rely on it.
pub const ENV_DATA_DIR: &str = "LOKMAGAME_DATA_DIR";

// `ProjectDirs` qualifier / organization. Both are intentionally empty (the
// final values are a product decision), giving `%LOCALAPPDATA%\LokmaGame\data`
// on Windows, `~/Library/Application Support/LokmaGame` on macOS and
// `$XDG_DATA_HOME/lokmagame` on Linux.
const QUALIFIER: &str = "";
const ORGANIZATION: &str = "";
const APPLICATION: &str = "LokmaGame";

#[derive(Debug)]
pub enum PathsError {
    /// No home directory could be determined and no override was given.
    NoDataDir,
}

impl fmt::Display for PathsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDataDir => write!(
                f,
                "cannot determine a data directory; set {ENV_DATA_DIR} to choose one"
            ),
        }
    }
}

impl std::error::Error for PathsError {}

/// Picks the data directory: a non-empty override wins over the platform
/// directory. Pure, so it can be tested without touching the environment.
pub fn choose_data_dir(
    env_override: Option<OsString>,
    platform_dir: Option<PathBuf>,
) -> Result<PathBuf, PathsError> {
    match env_override {
        Some(dir) if !dir.is_empty() => Ok(PathBuf::from(dir)),
        _ => platform_dir.ok_or(PathsError::NoDataDir),
    }
}

/// The files that live in the data directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPaths {
    dir: PathBuf,
}

impl DataPaths {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Resolves the directory from `LOKMAGAME_DATA_DIR` or the platform
    /// default. Does not create it.
    pub fn resolve() -> Result<Self, PathsError> {
        let platform = ProjectDirs::from(QUALIFIER, ORGANIZATION, APPLICATION)
            .map(|dirs| dirs.data_local_dir().to_path_buf());
        choose_data_dir(std::env::var_os(ENV_DATA_DIR), platform).map(Self::new)
    }

    /// Creates the directory (and parents) if missing.
    pub fn ensure_exists(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Game state.
    pub fn pet_file(&self) -> PathBuf {
        self.dir.join("pet.json")
    }

    /// Provider read positions.
    pub fn cursors_file(&self) -> PathBuf {
        self.dir.join("cursors.json")
    }

    /// User preferences (see `settings`).
    pub fn settings_file(&self) -> PathBuf {
        self.dir.join("settings.json")
    }

    /// Single-instance lock.
    pub fn lock_file(&self) -> PathBuf {
        self.dir.join("lokmagame.lock")
    }
}
