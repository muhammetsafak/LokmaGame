//! `settings.json`: user preferences that are not game state.
//!
//! Lives next to `pet.json`. Saving goes through the same crash-safe store
//! (atomic writes, `.bak`, a damaged file kept as `.corrupt-<ts>` and replaced,
//! read-only for a newer version). Reading the update-check choice for the
//! network decision ([`read_update_check_setting`]) is separate and does not
//! use the store: it only reads, moves nothing, and treats a damaged or newer
//! file as "checks off".
//! Currently one setting: whether the app may check for updates (ADR-015).

use serde::{Deserialize, Serialize};

use crate::paths::DataPaths;
use crate::store::{Document, JsonStore};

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
    /// `settings.json` is from a newer version, is damaged or cannot be read,
    /// so the user's choice is unknown (a default is not their choice).
    /// Anything that would use the network must treat this as off; the user
    /// can switch checks on again from the menu, which writes a fresh file.
    Unknown {
        reason: &'static str,
    },
}

/// `reason` of [`UpdateCheckSetting::Unknown`]: written by a newer version.
pub const REASON_NEWER: &str = "newer_settings_version";
/// `reason`: the file exists but is not a valid `settings.json`.
pub const REASON_CORRUPT: &str = "settings_corrupt";
/// `reason`: the file exists but could not be read.
pub const REASON_UNREADABLE: &str = "settings_unreadable";

impl UpdateCheckSetting {
    /// `true` only when the user's choice is known to be "on".
    pub fn allows_checks(&self) -> bool {
        matches!(self, Self::Enabled)
    }
}

/// Reads the update-check choice from `settings.json`.
///
/// Only a file that does not exist at all means the default (on). A file that
/// is damaged (not JSON, no or a wrong `schema_version`, wrong types), from a
/// newer version or unreadable is [`UpdateCheckSetting::Unknown`], which never
/// allows checks: the user's earlier choice may have been "off", and falling
/// back to the default would silently turn the network on.
///
/// This is a pure read: nothing is moved or written. A damaged file stays
/// where it is (so the answer is the same on every start) until the user
/// switches checks on from the menu; that save goes through [`SettingsStore`],
/// which keeps the damaged file as `settings.json.corrupt-<ts>` and writes a
/// fresh, valid one.
pub fn read_update_check_setting(paths: &DataPaths) -> UpdateCheckSetting {
    let bytes = match std::fs::read(paths.settings_file()) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return UpdateCheckSetting::Enabled;
        }
        Err(_) => {
            return UpdateCheckSetting::Unknown {
                reason: REASON_UNREADABLE,
            };
        }
    };
    classify(&bytes)
}

fn classify(bytes: &[u8]) -> UpdateCheckSetting {
    let corrupt = UpdateCheckSetting::Unknown {
        reason: REASON_CORRUPT,
    };
    let Ok(raw) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return corrupt;
    };
    let Some(version) = raw
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
    else {
        return corrupt;
    };
    if version > u64::from(SettingsFile::SCHEMA_VERSION) {
        return UpdateCheckSetting::Unknown {
            reason: REASON_NEWER,
        };
    }
    // Version 1 is the only one that exists: anything else is damage.
    if version != u64::from(SettingsFile::SCHEMA_VERSION) {
        return corrupt;
    }
    match serde_json::from_value::<SettingsFile>(raw) {
        Ok(file) if file.update_check_enabled => UpdateCheckSetting::Enabled,
        Ok(_) => UpdateCheckSetting::Disabled,
        Err(_) => corrupt,
    }
}

impl Document for SettingsFile {
    const SCHEMA_VERSION: u32 = SettingsFile::SCHEMA_VERSION;

    fn schema_version(&self) -> u32 {
        self.schema_version
    }
}
