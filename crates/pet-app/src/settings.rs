//! `settings.json`: user preferences that are not game state.
//!
//! Lives next to `pet.json` and uses the same crash-safe store (atomic writes,
//! `.bak`, quarantine of a damaged file, read-only for a newer version).
//! Currently one setting: whether the app may check for updates (ADR-015).

use serde::{Deserialize, Serialize};

use crate::paths::DataPaths;
use crate::store::{Document, JsonStore, LoadSource};

/// Store for `settings.json`.
pub type SettingsStore = JsonStore<SettingsFile>;

/// `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsFile {
    pub schema_version: u32,
    /// Background update checks (window mode only). On by default.
    #[serde(default = "default_update_check_enabled")]
    pub update_check_enabled: bool,
}

fn default_update_check_enabled() -> bool {
    true
}

impl SettingsFile {
    pub const SCHEMA_VERSION: u32 = 1;
}

impl Default for SettingsFile {
    fn default() -> Self {
        Self {
            schema_version: Self::SCHEMA_VERSION,
            update_check_enabled: default_update_check_enabled(),
        }
    }
}

/// What the user chose for update checks, as far as it can be known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckSetting {
    Enabled,
    Disabled,
    /// `settings.json` is from a newer version or cannot be read, so the
    /// user's choice is unknown (the loaded default is not their choice).
    /// Anything that would use the network must treat this as off.
    Unknown {
        reason: &'static str,
    },
}

impl UpdateCheckSetting {
    /// `true` only when the user's choice is known to be "on".
    pub fn allows_checks(&self) -> bool {
        matches!(self, Self::Enabled)
    }
}

/// Reads the update-check choice from `settings.json` (a missing file is the
/// default: on). Never invents a value for a file it cannot interpret.
pub fn read_update_check_setting(paths: &DataPaths, now_unix_ms: i64) -> UpdateCheckSetting {
    let loaded = SettingsStore::new(paths.settings_file()).load(now_unix_ms, SettingsFile::default);
    match loaded {
        Ok(loaded) => match loaded.source {
            LoadSource::FutureVersion { .. } => UpdateCheckSetting::Unknown {
                reason: "newer_settings_version",
            },
            _ if loaded.document.update_check_enabled => UpdateCheckSetting::Enabled,
            _ => UpdateCheckSetting::Disabled,
        },
        Err(_) => UpdateCheckSetting::Unknown {
            reason: "settings_unreadable",
        },
    }
}

impl Document for SettingsFile {
    const SCHEMA_VERSION: u32 = SettingsFile::SCHEMA_VERSION;

    fn schema_version(&self) -> u32 {
        self.schema_version
    }
}
