//! Persistence, recovery, startup catch-up and the instance lock. Every test
//! works in its own temporary directory; the real data directory is never
//! touched.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use pet_app::instance_lock::{InstanceLock, LockError};
use pet_app::paths::{DataPaths, choose_data_dir};
use pet_app::startup::{self, StartupError};
use pet_app::store::{
    CursorsFile, CursorsStore, Document, JsonStore, LoadSource, PetFile, PetStore, StoreError,
    WindowPosition,
};
use pet_core::{NEED_SCALE, PetState, Rules, advance};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::TempDir;

const HOUR_MS: i64 = 3_600_000;
const T0: i64 = 1_700_000_000_000;

fn setup() -> (TempDir, DataPaths) {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = DataPaths::new(dir.path());
    (dir, paths)
}

fn sample_state(rules: &Rules) -> PetState {
    let mut state = PetState::new(rules);
    state.hunger = 70 * NEED_SCALE + 123;
    state.happiness = 55 * NEED_SCALE;
    state.energy = 90 * NEED_SCALE;
    state.points = 42;
    state.xp = 7;
    state.token_remainder = 5;
    state.active_remainder_ms = 1234;
    state.streak_ms = 1_234_000;
    state.away_ms = 45_000;
    state.bonus_remainder = 50;
    state
}

fn default_file(rules: &Rules) -> PetFile {
    PetFile::new(&PetState::new(rules), T0, None)
}

fn load_pet(store: &mut PetStore, rules: &Rules) -> (PetFile, LoadSource) {
    let loaded = store.load(T0, || default_file(rules)).expect("load");
    (loaded.document, loaded.source)
}

fn corrupt_files(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(".corrupt-"))
        })
        .collect()
}

// --- paths -----------------------------------------------------------------

#[test]
fn env_override_wins_and_empty_override_is_ignored() {
    let platform = Some(PathBuf::from("/platform"));
    let chosen = choose_data_dir(Some(OsString::from("/custom")), platform.clone()).unwrap();
    assert_eq!(chosen, PathBuf::from("/custom"));

    let chosen = choose_data_dir(Some(OsString::new()), platform.clone()).unwrap();
    assert_eq!(chosen, PathBuf::from("/platform"));
    let chosen = choose_data_dir(None, platform).unwrap();
    assert_eq!(chosen, PathBuf::from("/platform"));

    assert!(choose_data_dir(None, None).is_err());
}

#[test]
fn data_paths_name_the_documented_files() {
    let paths = DataPaths::new("data");
    assert_eq!(paths.pet_file(), Path::new("data").join("pet.json"));
    assert_eq!(paths.cursors_file(), Path::new("data").join("cursors.json"));
}

// --- store: happy path -----------------------------------------------------

#[test]
fn missing_file_yields_the_default() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let mut store = PetStore::new(paths.pet_file());
    let (file, source) = load_pet(&mut store, &rules);
    assert_eq!(source, LoadSource::Missing);
    assert_eq!(file, default_file(&rules));
    assert!(!store.is_read_only());
}

#[test]
fn save_then_load_round_trips_everything() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let state = sample_state(&rules);
    let position = Some(WindowPosition { x: 120.5, y: -30.0 });

    let store = PetStore::new(paths.pet_file());
    store.save(&PetFile::new(&state, T0, position)).unwrap();

    let mut store = PetStore::new(paths.pet_file());
    let (file, source) = load_pet(&mut store, &rules);
    assert_eq!(source, LoadSource::Primary);
    assert_eq!(file.saved_at, T0);
    assert_eq!(file.window_position, position);
    assert_eq!(file.to_state(&rules), state);
}

#[test]
fn on_disk_envelope_has_the_documented_fields() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    PetStore::new(paths.pet_file())
        .save(&PetFile::new(&sample_state(&rules), T0, None))
        .unwrap();

    let raw: Value = serde_json::from_slice(&fs::read(paths.pet_file()).unwrap()).unwrap();
    assert_eq!(raw["schema_version"], 1);
    assert_eq!(raw["saved_at"], T0);
    assert_eq!(raw["pet"]["points"], 42);
    assert_eq!(raw["pet"]["streak_ms"], 1_234_000);
    assert_eq!(raw["pet"]["away_ms"], 45_000);
    assert_eq!(raw["pet"]["bonus_remainder"], 50);
    assert!(raw.get("window_position").is_none());
}

#[test]
fn a_file_without_streak_fields_loads_with_a_zero_streak_at_schema_one() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let mut raw = serde_json::to_value(PetFile::new(&sample_state(&rules), T0, None)).unwrap();
    let pet = raw["pet"].as_object_mut().unwrap();
    for field in ["streak_ms", "away_ms", "bonus_remainder"] {
        assert!(pet.remove(field).is_some());
    }
    assert_eq!(raw["schema_version"], 1);
    fs::write(paths.pet_file(), serde_json::to_vec(&raw).unwrap()).unwrap();

    let mut store = PetStore::new(paths.pet_file());
    let (file, source) = load_pet(&mut store, &rules);
    assert_eq!(source, LoadSource::Primary);
    assert!(corrupt_files(paths.dir()).is_empty());
    let state = file.to_state(&rules);
    assert_eq!(
        (state.streak_ms, state.away_ms, state.bonus_remainder),
        (0, 0, 0)
    );
    // Everything else came through.
    assert_eq!(state.points, 42);
    assert_eq!(state.active_remainder_ms, 1234);
}

#[test]
fn a_saved_away_time_past_the_break_is_clamped_on_load() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let mut state = sample_state(&rules);
    state.away_ms = rules.streak_break_ms + 10_000_000;
    state.bonus_remainder = 250;
    PetStore::new(paths.pet_file())
        .save(&PetFile::new(&state, T0, None))
        .unwrap();

    let mut store = PetStore::new(paths.pet_file());
    let (file, source) = load_pet(&mut store, &rules);
    assert_eq!(source, LoadSource::Primary);
    let loaded = file.to_state(&rules);
    assert_eq!(loaded.away_ms, rules.streak_break_ms);
    assert_eq!(loaded.bonus_remainder, 50);
    // The break threshold was passed, so the streak is gone with it.
    assert_eq!(loaded.streak_ms, 0);
}

#[test]
fn a_lowered_break_threshold_does_not_revive_a_streak_on_load() {
    let (_dir, paths) = setup();
    let mut state = sample_state(&Rules::default());
    state.streak_ms = 2_400_000;
    state.away_ms = 250_000;
    PetStore::new(paths.pet_file())
        .save(&PetFile::new(&state, T0, None))
        .unwrap();

    // Under the default 300 s threshold the streak is intact...
    let rules = Rules::default();
    let mut store = PetStore::new(paths.pet_file());
    let (file, _) = load_pet(&mut store, &rules);
    let loaded = file.to_state(&rules);
    assert_eq!((loaded.streak_ms, loaded.away_ms), (2_400_000, 250_000));

    // ...but a file read under a 200 s threshold is already past the break.
    let lowered = Rules {
        streak_break_ms: 200_000,
        ..Rules::default()
    };
    let loaded = file.to_state(&lowered);
    assert_eq!((loaded.streak_ms, loaded.away_ms), (0, 200_000));
    assert_eq!(
        loaded.streak_status(&lowered).phase,
        pet_core::StreakPhase::Away
    );
    assert_eq!(loaded.streak_status(&lowered).bonus_percent, 0);
}

#[test]
fn save_leaves_no_temporary_file_and_keeps_the_previous_copy_as_bak() {
    let (dir, paths) = setup();
    let rules = Rules::default();
    let store = PetStore::new(paths.pet_file());

    let mut first = PetState::new(&rules);
    first.points = 1;
    let mut second = PetState::new(&rules);
    second.points = 2;
    store.save(&PetFile::new(&first, T0, None)).unwrap();
    assert!(!store.backup_path().exists(), "no backup before a 2nd save");
    store.save(&PetFile::new(&second, T0, None)).unwrap();

    let mut names: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["pet.json", "pet.json.bak"]);

    let bak: PetFile = serde_json::from_slice(&fs::read(store.backup_path()).unwrap()).unwrap();
    assert_eq!(bak.pet.points, 1);
}

// --- store: damage ---------------------------------------------------------

/// Saves two generations (so a `.bak` exists), returns the older points value
/// that the backup holds.
fn save_two_generations(paths: &DataPaths, rules: &Rules) -> u64 {
    let store = PetStore::new(paths.pet_file());
    let mut older = PetState::new(rules);
    older.points = 11;
    let mut newer = PetState::new(rules);
    newer.points = 22;
    store.save(&PetFile::new(&older, T0, None)).unwrap();
    store.save(&PetFile::new(&newer, T0, None)).unwrap();
    11
}

#[test]
fn corrupt_main_file_falls_back_to_the_backup() {
    let garbage: [&[u8]; 6] = [
        b"",                                                                 // empty
        b"   \n",                                                            // whitespace only
        b"this is not json",                                                 // garbage
        b"{\"schema_version\":1,\"saved_at\":17",                            // half-written
        b"{\"schema_version\":1,\"saved_at\":1,\"pet\":{\"hunger\":\"x\"}}", // wrong types
        b"null", // valid JSON, wrong shape
    ];
    for bytes in garbage {
        let (_dir, paths) = setup();
        let rules = Rules::default();
        let backup_points = save_two_generations(&paths, &rules);
        fs::write(paths.pet_file(), bytes).unwrap();

        let mut store = PetStore::new(paths.pet_file());
        let (file, source) = load_pet(&mut store, &rules);
        assert!(
            matches!(source, LoadSource::Backup { .. }),
            "{bytes:?} -> {source:?}"
        );
        assert_eq!(file.pet.points, backup_points);
    }
}

#[test]
fn corrupt_main_file_is_kept_when_the_backup_is_used_and_survives_later_saves() {
    let (dir, paths) = setup();
    let rules = Rules::default();
    let backup_points = save_two_generations(&paths, &rules);
    let broken = b"{\"schema_version\":1,\"saved_at\":17";
    fs::write(paths.pet_file(), broken).unwrap();

    let mut store = PetStore::new(paths.pet_file());
    let (file, source) = load_pet(&mut store, &rules);
    assert!(matches!(source, LoadSource::Backup { .. }), "{source:?}");
    assert_eq!(file.pet.points, backup_points);

    let kept = corrupt_files(dir.path());
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(
        kept[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("pet.json.corrupt-")
    );
    assert_eq!(fs::read(&kept[0]).unwrap(), broken, "bytes preserved");
    assert!(
        store.backup_path().exists(),
        "the good backup stays in place"
    );

    // Later saves neither destroy the evidence nor touch the store's health.
    store.save(&file).unwrap();
    store.save(&file).unwrap();
    assert_eq!(fs::read(&kept[0]).unwrap(), broken);
    let (_, source) = load_pet(&mut store, &rules);
    assert_eq!(source, LoadSource::Primary);
    assert_eq!(corrupt_files(dir.path()).len(), 1);
}

/// A main file that cannot be moved (another process holds it without
/// delete sharing) must not keep the app from opening off a good backup; the
/// broken bytes are copied instead.
#[cfg(windows)]
#[test]
fn an_unmovable_corrupt_main_file_is_copied_and_the_backup_still_opens() {
    use std::os::windows::fs::OpenOptionsExt;

    let (dir, paths) = setup();
    let rules = Rules::default();
    let backup_points = save_two_generations(&paths, &rules);
    let broken = b"{\"schema_version\":1,\"saved_at\":17";
    fs::write(paths.pet_file(), broken).unwrap();

    // FILE_SHARE_READ only: readable by others, but not renamable.
    let holder = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(paths.pet_file())
        .unwrap();

    let mut store = PetStore::new(paths.pet_file());
    let (file, source) = load_pet(&mut store, &rules);
    assert!(matches!(source, LoadSource::Backup { .. }), "{source:?}");
    assert_eq!(file.pet.points, backup_points);

    let kept = corrupt_files(dir.path());
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(fs::read(&kept[0]).unwrap(), broken, "bytes preserved");

    drop(holder);
    store.save(&file).unwrap();
    assert_eq!(fs::read(&kept[0]).unwrap(), broken, "copy survives a save");
    let (_, source) = load_pet(&mut store, &rules);
    assert_eq!(source, LoadSource::Primary);
}

#[test]
fn a_missing_main_file_leaves_no_corrupt_copy_when_the_backup_is_used() {
    let (dir, paths) = setup();
    let rules = Rules::default();
    save_two_generations(&paths, &rules);
    fs::remove_file(paths.pet_file()).unwrap();

    let mut store = PetStore::new(paths.pet_file());
    let (_, source) = load_pet(&mut store, &rules);
    assert!(matches!(source, LoadSource::Backup { .. }), "{source:?}");
    assert!(corrupt_files(dir.path()).is_empty());
}

#[test]
fn missing_main_file_with_a_backup_recovers_the_backup() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let backup_points = save_two_generations(&paths, &rules);
    fs::remove_file(paths.pet_file()).unwrap();

    let mut store = PetStore::new(paths.pet_file());
    let (file, source) = load_pet(&mut store, &rules);
    assert!(matches!(source, LoadSource::Backup { .. }), "{source:?}");
    assert_eq!(file.pet.points, backup_points);
}

#[test]
fn corrupt_main_and_corrupt_backup_keep_the_broken_file_and_start_fresh() {
    let (dir, paths) = setup();
    let rules = Rules::default();
    save_two_generations(&paths, &rules);
    let broken = b"{\"schema_version\":1,\"sav";
    fs::write(paths.pet_file(), broken).unwrap();
    let mut store = PetStore::new(paths.pet_file());
    fs::write(store.backup_path(), b"also broken").unwrap();

    let (file, source) = load_pet(&mut store, &rules);
    let LoadSource::Reset {
        corrupt_copy: Some(copy),
        ..
    } = source
    else {
        panic!("expected Reset with a corrupt copy, got {source:?}");
    };
    assert_eq!(file, default_file(&rules));
    assert_eq!(fs::read(&copy).unwrap(), broken, "bytes preserved");
    assert!(
        copy.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("pet.json.corrupt-")
    );
    assert!(!paths.pet_file().exists(), "broken file moved away");
    assert_eq!(corrupt_files(dir.path()).len(), 1);

    // The store works again afterwards.
    store.save(&file).unwrap();
    let (_, source) = load_pet(&mut store, &rules);
    assert_eq!(source, LoadSource::Primary);
}

#[test]
fn corrupt_main_without_a_backup_is_kept_and_reset() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    fs::write(paths.pet_file(), b"").unwrap();

    let mut store = PetStore::new(paths.pet_file());
    let (_, source) = load_pet(&mut store, &rules);
    assert!(
        matches!(
            source,
            LoadSource::Reset {
                corrupt_copy: Some(_),
                ..
            }
        ),
        "{source:?}"
    );
}

#[test]
fn quarantine_names_never_collide() {
    let (dir, paths) = setup();
    let rules = Rules::default();
    for round in 0..3u8 {
        fs::write(paths.pet_file(), [b'x', round]).unwrap();
        let mut store = PetStore::new(paths.pet_file());
        load_pet(&mut store, &rules);
    }
    assert_eq!(corrupt_files(dir.path()).len(), 3);
}

#[test]
fn saving_never_replaces_a_good_backup_with_a_broken_file() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let backup_points = save_two_generations(&paths, &rules);
    fs::write(paths.pet_file(), b"{broken").unwrap();

    let mut store = PetStore::new(paths.pet_file());
    let (file, _) = load_pet(&mut store, &rules); // recovered from .bak
    store.save(&file).unwrap();

    let bak: PetFile = serde_json::from_slice(&fs::read(store.backup_path()).unwrap()).unwrap();
    assert_eq!(bak.pet.points, backup_points);
}

#[test]
fn unknown_extra_fields_are_ignored() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let mut raw = serde_json::to_value(default_file(&rules)).unwrap();
    raw["added_later"] = json!({"anything": true});
    fs::write(paths.pet_file(), serde_json::to_vec(&raw).unwrap()).unwrap();

    let mut store = PetStore::new(paths.pet_file());
    let (_, source) = load_pet(&mut store, &rules);
    assert_eq!(source, LoadSource::Primary);
}

#[test]
fn non_finite_window_position_is_rejected_before_writing() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let store = PetStore::new(paths.pet_file());
    let file = PetFile::new(
        &PetState::new(&rules),
        T0,
        Some(WindowPosition {
            x: f32::NAN,
            y: 0.0,
        }),
    );
    assert!(matches!(store.save(&file), Err(StoreError::Invalid(_))));
    assert!(!paths.pet_file().exists());
}

#[test]
fn a_document_with_the_wrong_schema_version_is_not_saved() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let store = PetStore::new(paths.pet_file());
    let mut file = default_file(&rules);
    file.schema_version = 7;
    assert!(matches!(store.save(&file), Err(StoreError::Invalid(_))));
}

// --- store: versions -------------------------------------------------------

#[test]
fn future_schema_version_is_left_untouched_and_read_only() {
    let (dir, paths) = setup();
    let rules = Rules::default();
    let future = br#"{"schema_version": 99, "saved_at": 5, "pet": {"new_shape": true}}"#;
    fs::write(paths.pet_file(), future).unwrap();

    let mut store = PetStore::new(paths.pet_file());
    let (file, source) = load_pet(&mut store, &rules);
    assert_eq!(source, LoadSource::FutureVersion { found: 99 });
    assert_eq!(file, default_file(&rules), "in-memory default only");
    assert!(store.is_read_only());

    assert!(matches!(store.save(&file), Err(StoreError::ReadOnly)));
    assert_eq!(fs::read(paths.pet_file()).unwrap(), future);
    assert!(corrupt_files(dir.path()).is_empty());
    assert!(!store.backup_path().exists());
}

#[test]
fn save_without_a_prior_load_never_overwrites_a_newer_file() {
    let (dir, paths) = setup();
    let future = br#"{"schema_version": 99, "providers": {"new": 1}}"#;
    fs::write(paths.cursors_file(), future).unwrap();

    let store = CursorsStore::new(paths.cursors_file()); // load() never called
    assert!(matches!(
        store.save(&CursorsFile::new()),
        Err(StoreError::ReadOnly)
    ));
    assert_eq!(fs::read(paths.cursors_file()).unwrap(), future);
    assert!(!store.backup_path().exists());
    assert!(corrupt_files(dir.path()).is_empty());
}

#[test]
fn missing_or_zero_schema_version_counts_as_corrupt() {
    for body in [
        r#"{"saved_at":1,"pet":{}}"#,
        r#"{"schema_version":0}"#,
        r#"{"schema_version":"1"}"#,
    ] {
        let (_dir, paths) = setup();
        let rules = Rules::default();
        fs::write(paths.pet_file(), body).unwrap();
        let mut store = PetStore::new(paths.pet_file());
        let (_, source) = load_pet(&mut store, &rules);
        assert!(
            matches!(source, LoadSource::Reset { .. }),
            "{body}: {source:?}"
        );
    }
}

/// A test-only document at schema version 2, migrating `{n}` (v1) to
/// `{n, label}`.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Counter {
    schema_version: u32,
    n: u32,
    label: String,
}

impl Document for Counter {
    const SCHEMA_VERSION: u32 = 2;

    fn schema_version(&self) -> u32 {
        self.schema_version
    }

    fn migrate(mut raw: Value, from: u32) -> Result<Value, String> {
        if from != 1 {
            return Err(format!("unsupported version {from}"));
        }
        raw["label"] = json!("migrated");
        raw["schema_version"] = json!(2);
        Ok(raw)
    }
}

#[test]
fn older_files_are_migrated_and_the_original_is_kept() {
    let (_dir, paths) = setup();
    let path = paths.dir().join("counter.json");
    let original = br#"{"schema_version": 1, "n": 5}"#;
    fs::write(&path, original).unwrap();

    let mut store: JsonStore<Counter> = JsonStore::new(&path);
    let loaded = store
        .load(T0, || panic!("default must not be needed"))
        .unwrap();
    assert_eq!(loaded.source, LoadSource::Migrated { from: 1 });
    assert_eq!(
        loaded.document,
        Counter {
            schema_version: 2,
            n: 5,
            label: "migrated".into()
        }
    );
    assert_eq!(
        fs::read(paths.dir().join("counter.json.v1.bak")).unwrap(),
        original
    );

    // Saving writes the new version and the file then loads as current.
    store.save(&loaded.document).unwrap();
    let mut reload: JsonStore<Counter> = JsonStore::new(&path);
    let again = reload.load(T0, || panic!("no default")).unwrap();
    assert_eq!(again.source, LoadSource::Primary);
}

#[test]
fn an_old_file_whose_migrated_contents_are_invalid_counts_as_corrupt() {
    let (_dir, paths) = setup();
    let path = paths.dir().join("counter.json");
    fs::write(&path, br#"{"schema_version": 1, "n": "not a number"}"#).unwrap();

    let mut store: JsonStore<Counter> = JsonStore::new(&path);
    let loaded = store
        .load(T0, || Counter {
            schema_version: 2,
            n: 0,
            label: "fresh".into(),
        })
        .unwrap();
    assert!(matches!(loaded.source, LoadSource::Reset { .. }));
    assert_eq!(loaded.document.label, "fresh");
}

// --- cursors.json ----------------------------------------------------------

#[test]
fn cursors_file_has_the_same_guarantees() {
    let (_dir, paths) = setup();
    let store = CursorsStore::new(paths.cursors_file());

    let mut first = CursorsFile::new();
    first.providers.insert(
        "codex".into(),
        json!({"files": {"a.jsonl": {"offset": 10}}}),
    );
    store.save(&first).unwrap();
    let mut second = first.clone();
    second
        .providers
        .insert("claude_code".into(), json!({"files": {}}));
    store.save(&second).unwrap();

    fs::write(paths.cursors_file(), b"{broken").unwrap();
    let mut store = CursorsStore::new(paths.cursors_file());
    let loaded = store.load(T0, CursorsFile::new).unwrap();
    assert!(matches!(loaded.source, LoadSource::Backup { .. }));
    assert_eq!(loaded.document, first);

    // The broken file is kept here too, and a later save leaves it alone.
    let kept = corrupt_files(paths.cursors_file().parent().unwrap());
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(fs::read(&kept[0]).unwrap(), b"{broken");
    store.save(&second).unwrap();
    assert_eq!(fs::read(&kept[0]).unwrap(), b"{broken");
}

// --- startup ---------------------------------------------------------------

fn save_at(paths: &DataPaths, state: &PetState, saved_at: i64) {
    PetStore::new(paths.pet_file())
        .save(&PetFile::new(state, saved_at, None))
        .unwrap();
}

#[test]
fn first_start_creates_a_fresh_pet_without_advancing() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let started = startup::open(&paths, &rules, T0).unwrap();
    assert_eq!(started.state, PetState::new(&rules));
    assert_eq!(started.report.load, LoadSource::Missing);
    assert_eq!(started.report.offline.accounted_ms, 0);
    assert_eq!(started.opened_at_ms, T0);
}

#[test]
fn three_hours_closed_decays_the_needs_by_three_hours() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let saved = PetState::new(&rules);
    save_at(&paths, &saved, T0);

    let started = startup::open(&paths, &rules, T0 + 3 * HOUR_MS).unwrap();

    let mut expected = saved.clone();
    advance(&mut expected, &rules, 3 * HOUR_MS);
    assert_eq!(started.state, expected);
    // Default rules: hunger 4/h, happiness 3/h, energy 2/h.
    assert_eq!(started.state.hunger, (100 - 12) * NEED_SCALE);
    assert_eq!(started.state.happiness, (100 - 9) * NEED_SCALE);
    assert_eq!(started.state.energy, (100 - 6) * NEED_SCALE);
    assert_eq!(started.report.load, LoadSource::Primary);
    assert_eq!(started.report.offline.accounted_ms, (3 * HOUR_MS) as u64);
    assert!(!started.report.offline.clock_went_backwards);
}

#[test]
fn accounted_ms_matches_the_decay_advance_really_applied() {
    // Large need range and slow decay so nothing saturates.
    let rules = Rules {
        need_max: 1000,
        hunger_decay_per_hour: 1,
        ..Rules::default()
    };
    for (elapsed, expected_ms) in [
        (3 * HOUR_MS, 3 * HOUR_MS),
        (100 * HOUR_MS, rules.offline_cap_ms as i64),
        (-HOUR_MS, 0),
    ] {
        let (_dir, paths) = setup();
        let saved = PetState::new(&rules);
        save_at(&paths, &saved, T0);

        let started = startup::open(&paths, &rules, T0 + elapsed).unwrap();
        let lost_ticks = saved.hunger - started.state.hunger;
        let accounted = started.report.offline.accounted_ms;
        assert_eq!(accounted, expected_ms as u64);
        assert_eq!(
            lost_ticks,
            u64::from(rules.hunger_decay_per_hour) * accounted
        );
    }
}

#[test]
fn a_hundred_hours_closed_count_as_forty_eight() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let saved = PetState::new(&rules);
    save_at(&paths, &saved, T0);

    let started = startup::open(&paths, &rules, T0 + 100 * HOUR_MS).unwrap();

    let mut capped = saved.clone();
    advance(&mut capped, &rules, 48 * HOUR_MS);
    assert_eq!(started.state, capped);
    // Energy shows the difference: 100 - 2*48 = 4 left (100 h would empty it).
    assert_eq!(started.state.energy, 4 * NEED_SCALE);
    assert_eq!(started.report.offline.elapsed_ms, 100 * HOUR_MS);
    assert_eq!(started.report.offline.accounted_ms, (48 * HOUR_MS) as u64);
}

#[test]
fn a_state_saved_in_the_future_opens_unchanged() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let saved = sample_state(&rules);
    save_at(&paths, &saved, T0 + 5 * HOUR_MS); // clock was set back since

    let started = startup::open(&paths, &rules, T0).unwrap();
    assert_eq!(started.state, saved);
    assert!(started.report.offline.clock_went_backwards);
    assert_eq!(started.report.offline.accounted_ms, 0);
    assert_eq!(started.report.offline.elapsed_ms, -5 * HOUR_MS);
}

#[test]
fn needs_above_the_rule_maximum_are_clamped() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let mut saved = PetState::new(&rules);
    saved.hunger = 500 * NEED_SCALE;
    save_at(&paths, &saved, T0);

    let started = startup::open(&paths, &rules, T0).unwrap();
    assert_eq!(started.state.hunger, u64::from(rules.need_max) * NEED_SCALE);
}

#[test]
fn window_position_survives_a_restart() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let position = WindowPosition { x: 10.0, y: 20.5 };
    PetStore::new(paths.pet_file())
        .save(&PetFile::new(&PetState::new(&rules), T0, Some(position)))
        .unwrap();

    let started = startup::open(&paths, &rules, T0).unwrap();
    assert_eq!(started.window_position, Some(position));
}

#[test]
fn startup_recovers_from_damage_and_reports_it() {
    let (dir, paths) = setup();
    let rules = Rules::default();
    fs::write(paths.pet_file(), b"{\"schema_version\":1,").unwrap();

    let started = startup::open(&paths, &rules, T0).unwrap();
    assert_eq!(started.state, PetState::new(&rules));
    assert!(matches!(started.report.load, LoadSource::Reset { .. }));
    assert_eq!(corrupt_files(dir.path()).len(), 1);
}

#[test]
fn startup_with_a_newer_file_runs_read_only() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let future = br#"{"schema_version": 42}"#;
    fs::write(paths.pet_file(), future).unwrap();

    let started = startup::open(&paths, &rules, T0).unwrap();
    assert_eq!(started.report.load, LoadSource::FutureVersion { found: 42 });
    assert!(started.store.is_read_only());
    let file = PetFile::new(&started.state, T0, None);
    assert!(matches!(
        started.store.save(&file),
        Err(StoreError::ReadOnly)
    ));
    assert_eq!(fs::read(paths.pet_file()).unwrap(), future);
}

// --- instance lock ---------------------------------------------------------

#[test]
fn a_second_lock_attempt_fails_until_the_first_is_released() {
    let (_dir, paths) = setup();
    let first = InstanceLock::acquire(&paths.lock_file()).unwrap();
    assert!(matches!(
        InstanceLock::acquire(&paths.lock_file()),
        Err(LockError::AlreadyRunning)
    ));
    drop(first);
    InstanceLock::acquire(&paths.lock_file()).expect("lock is free again");
}

#[test]
fn a_second_startup_on_the_same_data_dir_is_refused() {
    let (_dir, paths) = setup();
    let rules = Rules::default();
    let first = startup::open(&paths, &rules, T0).unwrap();
    assert!(matches!(
        startup::open(&paths, &rules, T0),
        Err(StartupError::AlreadyRunning)
    ));
    drop(first);
    startup::open(&paths, &rules, T0).expect("free after the first exits");
}
