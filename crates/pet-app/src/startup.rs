//! The startup sequence: lock, load, catch up on the time the app was closed.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use pet_core::{PetState, Rules, advance};

use crate::instance_lock::{InstanceLock, LockError};
use crate::paths::DataPaths;
use crate::store::{LoadSource, PetFile, PetStore, StoreError, WindowPosition};

#[derive(Debug)]
pub enum StartupError {
    /// Another instance holds the lock.
    AlreadyRunning,
    /// The data directory or lock file cannot be used.
    Io(std::io::Error),
    Store(StoreError),
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => write!(f, "another instance is already running"),
            Self::Io(err) => write!(f, "cannot use the data directory: {err}"),
            Self::Store(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for StartupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::AlreadyRunning => None,
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
        }
    }
}

/// How much closed-app time was applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OfflineReport {
    /// `now - saved_at` as measured, negative if the clock went backwards.
    pub elapsed_ms: i64,
    /// What `advance` actually accounted for: `0` for a backwards clock, at
    /// most `Rules::offline_cap_ms`. This mirrors the clamping inside
    /// `pet_core::advance` (core exposes no helper); the integration test
    /// `accounted_ms_matches_the_decay_advance_really_applied` pins the two
    /// together.
    pub accounted_ms: u64,
    /// The saved time lies in the future; the state was left unchanged.
    pub clock_went_backwards: bool,
}

#[derive(Debug)]
pub struct StartupReport {
    /// How `pet.json` was loaded; anything but `Primary`/`Missing` deserves a
    /// notice in the UI (recovered, reset, or read-only).
    pub load: LoadSource,
    pub offline: OfflineReport,
}

/// Everything the engine needs to start. The pet is current as of
/// `opened_at_ms`; keep `lock` alive for the whole run.
#[derive(Debug)]
pub struct Startup {
    pub state: PetState,
    pub window_position: Option<WindowPosition>,
    pub opened_at_ms: i64,
    pub store: PetStore,
    pub lock: InstanceLock,
    pub report: StartupReport,
}

/// Current wall-clock time in Unix milliseconds.
pub fn unix_now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_millis()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_millis()).unwrap_or(i64::MAX),
    }
}

/// Takes the instance lock, loads `pet.json` and applies the offline time.
///
/// The whole closed span goes to `advance` in a single call, so the offline
/// cap (`Rules::offline_cap_ms`) bounds it; a saved time in the future leaves
/// the state untouched. Nothing is written here: the engine saves (with
/// `opened_at_ms` as `saved_at`) on its normal schedule.
pub fn open(paths: &DataPaths, rules: &Rules, now_ms: i64) -> Result<Startup, StartupError> {
    paths.ensure_exists().map_err(StartupError::Io)?;
    let lock = InstanceLock::acquire(&paths.lock_file()).map_err(|err| match err {
        LockError::AlreadyRunning => StartupError::AlreadyRunning,
        LockError::Io(err) => StartupError::Io(err),
    })?;

    let mut store = PetStore::new(paths.pet_file());
    let loaded = store
        .load(now_ms, || PetFile::new(&PetState::new(rules), now_ms, None))
        .map_err(StartupError::Store)?;

    let mut state = loaded.document.to_state(rules);
    let elapsed_ms = now_ms.saturating_sub(loaded.document.saved_at);
    let accounted_ms = u64::try_from(elapsed_ms)
        .unwrap_or(0)
        .min(rules.offline_cap_ms);
    advance(&mut state, rules, elapsed_ms);

    Ok(Startup {
        state,
        window_position: loaded.document.window_position,
        opened_at_ms: now_ms,
        store,
        lock,
        report: StartupReport {
            load: loaded.source,
            offline: OfflineReport {
                elapsed_ms,
                accounted_ms,
                clock_went_backwards: elapsed_ms < 0,
            },
        },
    })
}
