//! `--diagnose` against synthetic records in temporary directories, both as a
//! library call and as the real binary. The binary is always started with
//! `LOKMAGAME_DATA_DIR`, `CLAUDE_CONFIG_DIR` and `CODEX_HOME` pointing into
//! the temporary directory, so the real `~/.claude`, `~/.codex` and data
//! directory are never touched.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use pet_app::diagnose;
use pet_app::engine::OpenError;
use pet_app::instance_lock::InstanceLock;
use pet_app::paths::DataPaths;
use pet_app::startup::{StartupError, unix_now_ms};
use pet_app::store::{PetFile, PetStore};
use pet_core::Rules;
use pet_sources::{ClaudeCodeProvider, CodexProvider, UnavailableSource};
use serde_json::Value;
use tempfile::TempDir;

struct Sandbox {
    _dir: TempDir,
    data: PathBuf,
    claude: PathBuf,
    codex: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().to_path_buf();
        let sandbox = Self {
            data: root.join("data"),
            claude: root.join("claude"),
            codex: root.join("codex"),
            _dir: dir,
        };
        fs::create_dir_all(&sandbox.codex).unwrap();
        sandbox
    }

    fn session(&self) -> PathBuf {
        self.claude.join("projects").join("demo").join("s.jsonl")
    }

    /// Runs the real binary with `--diagnose` and parses its summary.
    fn diagnose_binary(&self) -> Value {
        let output = self.run_binary(&["--diagnose"]);
        assert!(
            output.status.success(),
            "diagnose failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn run_binary(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_lokmagame"))
            .args(args)
            .env("LOKMAGAME_DATA_DIR", &self.data)
            .env("CLAUDE_CONFIG_DIR", &self.claude)
            .env("CODEX_HOME", &self.codex)
            .output()
            .unwrap()
    }
}

fn claude_line(request: &str, input: u64, output: u64) -> String {
    format!(
        "{{\"type\":\"assistant\",\"requestId\":\"{request}\",\"message\":{{\"id\":\"msg_{request}\",\"usage\":{{\"input_tokens\":{input},\"output_tokens\":{output},\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0}}}}}}\n"
    )
}

fn append(path: &Path, content: &str) {
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(content.as_bytes()).unwrap();
}

fn provider<'a>(summary: &'a Value, name: &str) -> &'a Value {
    summary["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("no provider {name} in {summary}"))
}

#[test]
fn the_binary_reports_zero_on_the_first_run_and_the_expected_points_after_an_append() {
    let sandbox = Sandbox::new();
    let session = sandbox.session();
    fs::create_dir_all(session.parent().unwrap()).unwrap();
    // History that exists before the first run must not be credited.
    fs::write(&session, claude_line("old", 500_000, 0)).unwrap();

    let first = sandbox.diagnose_binary();
    assert_eq!(first["token_points_earned"], 0);
    assert_eq!(first["pet"]["points"], 0);
    assert_eq!(first["scanned"], true);
    assert_eq!(first["state_load"], "missing");
    assert_eq!(first["saved"], true);
    assert_eq!(provider(&first, "claude_code")["status"]["state"], "ok");
    assert_eq!(provider(&first, "claude_code")["files_read"], 0);
    assert_eq!(
        provider(&first, "codex")["status"]["state"],
        "unavailable",
        "an empty CODEX_HOME has no sessions"
    );
    assert!(sandbox.data.join("pet.json").exists());
    assert!(sandbox.data.join("cursors.json").exists());

    // 10 000 input + 2 000 output tokens = 12 000 weighted = 12 points.
    append(&session, &claude_line("new", 10_000, 2_000));
    let second = sandbox.diagnose_binary();
    assert_eq!(second["state_load"], "primary");
    assert_eq!(second["token_points_earned"], 12);
    assert_eq!(second["pet"]["points"], 12);
    let claude = provider(&second, "claude_code");
    assert_eq!(claude["points_earned"], 12);
    assert_eq!(claude["tokens"]["input"], 10_000);
    assert_eq!(claude["tokens"]["output"], 2_000);
    assert_eq!(claude["files_read"], 1);

    // Nothing new: nothing earned, nothing lost.
    let third = sandbox.diagnose_binary();
    assert_eq!(third["token_points_earned"], 0);
    assert_eq!(third["pet"]["points"], 12);
}

#[test]
fn the_summary_names_the_idle_source_and_the_data_dir() {
    let sandbox = Sandbox::new();
    let summary = sandbox.diagnose_binary();
    let kind = summary["idle"]["kind"].as_str().unwrap();
    assert!(
        ["win32", "macos", "x11", "ext-idle-notify", "unavailable"].contains(&kind),
        "unexpected idle kind {kind}"
    );
    assert!(
        ["active", "idle", "unavailable"].contains(&summary["idle"]["status"].as_str().unwrap())
    );
    assert_eq!(
        summary["data_dir"].as_str().unwrap(),
        sandbox.data.display().to_string()
    );
}

#[test]
fn the_summary_reports_the_update_settings_without_touching_the_network() {
    let sandbox = Sandbox::new();
    let summary = sandbox.diagnose_binary();
    assert_eq!(summary["update"]["enabled"], true, "on by default");
    let key_id = summary["update"]["key_id"].as_str().unwrap();
    assert!(key_id.starts_with("SHA256:"), "{key_id}");
    let mut keys: Vec<_> = summary["update"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["enabled", "key_id"]);

    // An override that would fail loudly if the run tried to use it.
    let output = Command::new(env!("CARGO_BIN_EXE_lokmagame"))
        .arg("--diagnose")
        .env("LOKMAGAME_DATA_DIR", &sandbox.data)
        .env("CLAUDE_CONFIG_DIR", &sandbox.claude)
        .env("CODEX_HOME", &sandbox.codex)
        .env("LOKMAGAME_UPDATE_URL", "http://example.invalid/")
        .output()
        .unwrap();
    assert!(output.status.success());
}

#[test]
fn the_summary_follows_settings_json_for_update_checks() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.data).unwrap();
    fs::write(
        sandbox.data.join("settings.json"),
        br#"{"schema_version": 1, "update_check_enabled": false}"#,
    )
    .unwrap();
    let summary = sandbox.diagnose_binary();
    assert_eq!(summary["update"]["enabled"], false);
}

#[test]
fn the_summary_does_not_show_a_default_for_a_settings_file_it_cannot_interpret() {
    // Newer version: the user's choice (off) is in a file this build cannot
    // read; showing the default (on) would present it as if chosen.
    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.data).unwrap();
    let future = br#"{"schema_version": 99, "update_check_enabled": false}"#;
    fs::write(sandbox.data.join("settings.json"), future).unwrap();
    let summary = sandbox.diagnose_binary();
    assert!(summary["update"]["enabled"].is_null(), "{summary}");
    assert_eq!(summary["update"]["reason"], "newer_settings_version");
    assert!(summary["update"]["key_id"].is_string());
    assert_eq!(
        fs::read(sandbox.data.join("settings.json")).unwrap(),
        future
    );

    // Damaged: same answer, and nothing is moved or rewritten by the run.
    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.data).unwrap();
    fs::write(sandbox.data.join("settings.json"), b"{ not json").unwrap();
    let summary = sandbox.diagnose_binary();
    assert!(summary["update"]["enabled"].is_null(), "{summary}");
    assert_eq!(summary["update"]["reason"], "settings_corrupt");
    assert_eq!(
        fs::read(sandbox.data.join("settings.json")).unwrap(),
        b"{ not json"
    );
    assert!(!fs::read_dir(&sandbox.data).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("corrupt")
    }));

    // Unreadable: a directory sits where the file should be.
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.data.join("settings.json")).unwrap();
    let summary = sandbox.diagnose_binary();
    assert!(summary["update"]["enabled"].is_null(), "{summary}");
    assert_eq!(summary["update"]["reason"], "settings_unreadable");
}

#[test]
fn the_binary_rejects_unknown_arguments_without_touching_the_data_dir() {
    let sandbox = Sandbox::new();
    let output = sandbox.run_binary(&["--bogus"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(!sandbox.data.exists());
}

#[test]
fn a_running_instance_blocks_diagnose() {
    let sandbox = Sandbox::new();
    let paths = DataPaths::new(&sandbox.data);
    paths.ensure_exists().unwrap();
    let _held = InstanceLock::acquire(&paths.lock_file()).unwrap();

    let output = sandbox.run_binary(&["--diagnose"]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("already running"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn diagnose_leaves_a_newer_state_file_alone_and_skips_the_scan() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.data).unwrap();
    let future = br#"{"schema_version": 99}"#;
    fs::write(sandbox.data.join("cursors.json"), future).unwrap();

    let summary = sandbox.diagnose_binary();
    assert_eq!(summary["read_only"], true);
    assert_eq!(summary["scanned"], false);
    assert_eq!(summary["saved"], false);
    assert_eq!(summary["providers"].as_array().unwrap().len(), 0);
    assert_eq!(fs::read(sandbox.data.join("cursors.json")).unwrap(), future);
}

#[test]
fn diagnose_shows_no_pet_values_when_pet_json_is_from_a_newer_version() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.data).unwrap();
    let future = br#"{"schema_version": 99, "points": 1234}"#;
    fs::write(sandbox.data.join("pet.json"), future).unwrap();

    let summary = sandbox.diagnose_binary();
    assert_eq!(summary["state_load"], "future_version");
    assert!(
        summary["pet"].is_null(),
        "default values must not be shown as real: {summary}"
    );
    assert_eq!(summary["pet_locked"]["reason"], "newer_save_version");
    assert_eq!(summary["pet_locked"]["file_version"], 99);
    assert_eq!(
        summary["pet_locked"]["supported_version"],
        pet_app::store::PetFile::SCHEMA_VERSION
    );
    assert!(
        summary["pet_locked"]["message"]
            .as_str()
            .unwrap()
            .contains("99")
    );
    assert_eq!(summary["read_only"], true);
    assert_eq!(summary["scanned"], false);
    assert_eq!(summary["saved"], false);
    assert_eq!(fs::read(sandbox.data.join("pet.json")).unwrap(), future);
    let leftovers: Vec<_> = fs::read_dir(&sandbox.data)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("corrupt") || name.contains("bak"))
        .collect();
    assert!(leftovers.is_empty(), "unexpected files: {leftovers:?}");
}

#[test]
fn diagnose_output_for_an_unlocked_save_has_pet_values_and_no_lock_block() {
    let sandbox = Sandbox::new();
    sandbox.diagnose_binary();
    let summary = sandbox.diagnose_binary();
    assert_eq!(summary["state_load"], "primary");
    assert!(summary.get("pet_locked").is_none());
    let pet = summary["pet"].as_object().unwrap();
    let mut keys: Vec<_> = pet.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "energy",
            "happiness",
            "hunger",
            "level",
            "points",
            "streak",
            "token_remainder",
            "xp"
        ]
    );
    assert_eq!(
        pet["streak"],
        serde_json::json!({ "ms": 0, "bonus_percent": 0, "away_ms": 0, "phase": "steady" })
    );
    assert_eq!(pet["points"], 0);
    assert_eq!(pet["level"], 1);
    assert_eq!(pet["hunger"], 100);
}

/// Writes a `pet.json` the way the engine would, with the given streak fields.
fn write_pet_with_streak(sandbox: &Sandbox, streak_ms: u64, away_ms: u64) {
    let paths = DataPaths::new(&sandbox.data);
    paths.ensure_exists().unwrap();
    let rules = Rules::default();
    let mut state = pet_core::PetState::new(&rules);
    state.streak_ms = streak_ms;
    state.away_ms = away_ms;
    PetStore::new(paths.pet_file())
        .save(&PetFile::new(&state, unix_now_ms(), None))
        .unwrap();
}

#[test]
fn diagnose_reports_the_saved_streak_and_its_phase() {
    let sandbox = Sandbox::new();
    write_pet_with_streak(&sandbox, 1_800_000, 250_000);

    let summary = sandbox.diagnose_binary();
    assert_eq!(summary["state_load"], "primary");
    assert_eq!(
        summary["pet"]["streak"],
        serde_json::json!({
            "ms": 1_800_000,
            "bonus_percent": 50,
            "away_ms": 250_000,
            "phase": "at_risk"
        })
    );
}

#[test]
fn diagnose_token_flow_pays_the_bonus_and_resets_the_away_counter() {
    let sandbox = Sandbox::new();
    let session = sandbox.session();
    fs::create_dir_all(session.parent().unwrap()).unwrap();
    fs::write(&session, claude_line("old", 1_000, 0)).unwrap();
    sandbox.diagnose_binary();
    write_pet_with_streak(&sandbox, 1_800_000, 250_000);

    // 2 base points at x1.5: 3 points, and the away counter restarts.
    append(&session, &claude_line("new", 2_000, 0));
    let summary = sandbox.diagnose_binary();
    assert_eq!(summary["token_points_earned"], 3);
    assert_eq!(summary["pet"]["points"], 3);
    assert_eq!(summary["pet"]["streak"]["ms"], 1_800_000);
    assert_eq!(summary["pet"]["streak"]["away_ms"], 0);
    assert_eq!(summary["pet"]["streak"]["phase"], "steady");
}

#[test]
fn a_save_from_before_the_streak_existed_diagnoses_as_primary_with_no_streak() {
    let sandbox = Sandbox::new();
    sandbox.diagnose_binary();
    let pet_file = sandbox.data.join("pet.json");
    let mut raw: Value = serde_json::from_slice(&fs::read(&pet_file).unwrap()).unwrap();
    let pet = raw["pet"].as_object_mut().unwrap();
    for field in ["streak_ms", "away_ms", "bonus_remainder"] {
        pet.remove(field);
    }
    fs::write(&pet_file, serde_json::to_vec(&raw).unwrap()).unwrap();

    let summary = sandbox.diagnose_binary();
    assert_eq!(summary["state_load"], "primary");
    assert_eq!(summary["pet"]["streak"]["ms"], 0);
    assert_eq!(summary["pet"]["streak"]["phase"], "steady");
}

#[test]
fn the_library_call_works_with_explicit_sources() {
    let sandbox = Sandbox::new();
    let session = sandbox.session();
    fs::create_dir_all(session.parent().unwrap()).unwrap();
    fs::write(&session, claude_line("old", 1_000, 0)).unwrap();
    let paths = DataPaths::new(&sandbox.data);

    let run = |now_ms: i64| {
        diagnose::run(
            &paths,
            Rules::default(),
            Box::new(UnavailableSource::new("test")),
            vec![
                Box::new(ClaudeCodeProvider::new(Some(sandbox.claude.clone()))),
                Box::new(CodexProvider::new(Some(sandbox.codex.clone()))),
            ],
            now_ms,
        )
        .unwrap()
    };

    let now = unix_now_ms();
    let first = run(now);
    assert_eq!(first["token_points_earned"], 0);
    assert_eq!(first["idle"]["kind"], "unavailable");

    append(&session, &claude_line("new", 3_000, 0));
    let second = run(now + Duration::from_secs(60).as_millis() as i64);
    assert_eq!(second["token_points_earned"], 3);
    assert_eq!(second["pet"]["points"], 3);
}

#[test]
fn the_library_call_reports_a_held_lock_as_already_running() {
    let sandbox = Sandbox::new();
    let paths = DataPaths::new(&sandbox.data);
    paths.ensure_exists().unwrap();
    let _held = InstanceLock::acquire(&paths.lock_file()).unwrap();

    let err = diagnose::run(
        &paths,
        Rules::default(),
        Box::new(UnavailableSource::new("test")),
        vec![],
        unix_now_ms(),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        OpenError::Startup(StartupError::AlreadyRunning)
    ));
}
