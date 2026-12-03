//! `settings.json`: defaults, persistence and the store's recovery rules.
//! Every test works in its own temporary directory.

use std::fs;

use pet_app::paths::DataPaths;
use pet_app::settings::{
    SettingsFile, SettingsStore, UpdateCheckSetting, read_update_check_setting,
};
use pet_app::store::{LoadSource, StoreError};
use tempfile::TempDir;

const T0: i64 = 1_700_000_000_000;

fn setup() -> (TempDir, DataPaths) {
    let dir = tempfile::tempdir().unwrap();
    let paths = DataPaths::new(dir.path());
    (dir, paths)
}

fn load(store: &mut SettingsStore) -> (SettingsFile, LoadSource) {
    let loaded = store.load(T0, SettingsFile::default).unwrap();
    (loaded.document, loaded.source)
}

#[test]
fn the_file_is_settings_json_in_the_data_dir() {
    let (dir, paths) = setup();
    assert_eq!(paths.settings_file(), dir.path().join("settings.json"));
}

#[test]
fn update_checks_are_on_by_default() {
    let (_dir, paths) = setup();
    let mut store = SettingsStore::new(paths.settings_file());
    let (settings, source) = load(&mut store);
    assert_eq!(source, LoadSource::Missing);
    assert!(settings.update_check_enabled);
    assert_eq!(settings.schema_version, SettingsFile::SCHEMA_VERSION);
    assert_eq!(settings, SettingsFile::default());
}

#[test]
fn turning_the_check_off_survives_a_restart() {
    let (_dir, paths) = setup();
    let store = SettingsStore::new(paths.settings_file());
    store
        .save(&SettingsFile {
            update_check_enabled: false,
            ..SettingsFile::default()
        })
        .unwrap();

    let mut reopened = SettingsStore::new(paths.settings_file());
    let (settings, source) = load(&mut reopened);
    assert_eq!(source, LoadSource::Primary);
    assert!(!settings.update_check_enabled);

    // And back on.
    reopened.save(&SettingsFile::default()).unwrap();
    let (settings, _) = load(&mut SettingsStore::new(paths.settings_file()));
    assert!(settings.update_check_enabled);
}

#[test]
fn a_file_without_the_setting_gets_the_default() {
    let (_dir, paths) = setup();
    fs::write(paths.settings_file(), br#"{"schema_version": 1}"#).unwrap();
    let (settings, source) = load(&mut SettingsStore::new(paths.settings_file()));
    assert_eq!(source, LoadSource::Primary);
    assert!(settings.update_check_enabled);
}

#[test]
fn the_saved_file_is_json_with_a_schema_version() {
    let (_dir, paths) = setup();
    SettingsStore::new(paths.settings_file())
        .save(&SettingsFile::default())
        .unwrap();
    let raw: serde_json::Value =
        serde_json::from_slice(&fs::read(paths.settings_file()).unwrap()).unwrap();
    assert_eq!(raw["schema_version"], 1);
    assert_eq!(raw["update_check_enabled"], true);
}

#[test]
fn a_damaged_file_is_set_aside_and_the_default_used() {
    let (dir, paths) = setup();
    fs::write(paths.settings_file(), b"{ not json").unwrap();
    let mut store = SettingsStore::new(paths.settings_file());
    let (settings, source) = load(&mut store);
    assert!(matches!(source, LoadSource::Reset { .. }), "{source:?}");
    assert!(settings.update_check_enabled);
    let kept: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("settings.json.corrupt-"))
        .collect();
    assert_eq!(kept.len(), 1, "{kept:?}");
}

#[test]
fn a_newer_file_is_left_alone() {
    let (_dir, paths) = setup();
    let future = br#"{"schema_version": 99, "update_check_enabled": false}"#;
    fs::write(paths.settings_file(), future).unwrap();
    let mut store = SettingsStore::new(paths.settings_file());
    let (_, source) = load(&mut store);
    assert_eq!(source, LoadSource::FutureVersion { found: 99 });
    assert!(store.is_read_only());
    assert!(matches!(
        store.save(&SettingsFile::default()),
        Err(StoreError::ReadOnly)
    ));
    assert_eq!(fs::read(paths.settings_file()).unwrap(), future);
}

#[test]
fn the_update_check_choice_is_unknown_when_the_file_cannot_be_interpreted() {
    let (_dir, paths) = setup();
    let read = || read_update_check_setting(&paths);

    // Missing: the default, on.
    assert_eq!(read(), UpdateCheckSetting::Enabled);
    assert!(read().allows_checks());

    // The user's choices.
    let store = SettingsStore::new(paths.settings_file());
    store
        .save(&SettingsFile {
            update_check_enabled: false,
            ..SettingsFile::default()
        })
        .unwrap();
    assert_eq!(read(), UpdateCheckSetting::Disabled);
    assert!(!read().allows_checks());
    store.save(&SettingsFile::default()).unwrap();
    assert_eq!(read(), UpdateCheckSetting::Enabled);

    // A newer file that says "off": unknown, and never "allowed".
    fs::write(
        paths.settings_file(),
        br#"{"schema_version": 99, "update_check_enabled": false}"#,
    )
    .unwrap();
    let unknown = UpdateCheckSetting::Unknown {
        reason: "newer_settings_version",
    };
    assert_eq!(read(), unknown);
    assert!(!read().allows_checks());

    // Unreadable (a directory in its place).
    fs::remove_file(paths.settings_file()).unwrap();
    fs::create_dir(paths.settings_file()).unwrap();
    assert_eq!(
        read(),
        UpdateCheckSetting::Unknown {
            reason: "settings_unreadable"
        }
    );
    assert!(!read().allows_checks());
}

#[test]
fn a_damaged_file_never_falls_back_to_the_default_on() {
    let (dir, paths) = setup();
    let read = || read_update_check_setting(&paths);
    let corrupt = UpdateCheckSetting::Unknown {
        reason: "settings_corrupt",
    };

    // The user switched checks off; later the file gets damaged. The earlier
    // choice is lost with the file, and "off" must survive that.
    let store = SettingsStore::new(paths.settings_file());
    store
        .save(&SettingsFile {
            update_check_enabled: false,
            ..SettingsFile::default()
        })
        .unwrap();
    assert_eq!(read(), UpdateCheckSetting::Disabled);

    for damaged in [
        &b"{ not json"[..],
        b"",
        b"\xff\xfe\x00",
        b"null",
        b"[]",
        br#"{"update_check_enabled": false}"#,
        br#"{"schema_version": 0, "update_check_enabled": true}"#,
        br#"{"schema_version": "1", "update_check_enabled": true}"#,
        br#"{"schema_version": 1, "update_check_enabled": "yes"}"#,
        br#"{"schema_version": 1, "update_check_enabled": null}"#,
    ] {
        fs::write(paths.settings_file(), damaged).unwrap();
        assert_eq!(read(), corrupt, "{:?}", String::from_utf8_lossy(damaged));
        assert!(!read().allows_checks());
        // A read changes nothing: same answer next start, nothing moved.
        assert_eq!(fs::read(paths.settings_file()).unwrap(), damaged);
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().all(|name| !name.contains("corrupt")),
            "{names:?}"
        );
    }

    // A damaged file with a good backup is still damaged: off.
    store.save(&SettingsFile::default()).unwrap();
    store.save(&SettingsFile::default()).unwrap();
    assert!(store.backup_path().exists());
    fs::write(paths.settings_file(), b"{ not json").unwrap();
    assert_eq!(read(), corrupt);

    // Only a file that does not exist at all is the default (on).
    fs::remove_file(paths.settings_file()).unwrap();
    fs::remove_file(store.backup_path()).unwrap();
    assert_eq!(read(), UpdateCheckSetting::Enabled);
}

#[test]
fn a_valid_file_with_extra_or_missing_fields_still_reads() {
    let (_dir, paths) = setup();
    let read = || read_update_check_setting(&paths);
    fs::write(paths.settings_file(), br#"{"schema_version": 1}"#).unwrap();
    assert_eq!(read(), UpdateCheckSetting::Enabled);
    fs::write(
        paths.settings_file(),
        br#"{"schema_version": 1, "update_check_enabled": false, "later": 1}"#,
    )
    .unwrap();
    assert_eq!(read(), UpdateCheckSetting::Disabled);
}

#[test]
fn a_previous_valid_file_is_kept_as_backup() {
    let (_dir, paths) = setup();
    let store = SettingsStore::new(paths.settings_file());
    store.save(&SettingsFile::default()).unwrap();
    store
        .save(&SettingsFile {
            update_check_enabled: false,
            ..SettingsFile::default()
        })
        .unwrap();
    let backup: SettingsFile =
        serde_json::from_slice(&fs::read(store.backup_path()).unwrap()).unwrap();
    assert!(backup.update_check_enabled);
}
