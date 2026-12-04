//! `lokmagame --diagnose`: the whole pipeline without a window.
//!
//! Loads the state, reads the idle time once, scans every provider once,
//! feeds the results through the real engine, saves, and returns a JSON
//! summary. QA and the plan acceptance run it against temporary directories
//! (`LOKMAGAME_DATA_DIR`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`).
//!
//! The summary never contains record contents, only counts, statuses and
//! paths. It does not touch the network either: its `update` block only says
//! whether update checks are enabled and which release key is embedded.
//!
//! When `pet.json` comes from a newer version (the game is locked, as in the
//! window), no pet value is made up: `pet` is `null` and `pet_locked` says
//! which version was found and which one this build supports.

use std::cell::RefCell;

use pet_core::{Need, Rules, StreakPhase, TokenUsage};
use pet_sources::{
    ActivityStatus, IdleSource, ProviderStatus, UsageProvider, system_idle_source,
    system_usage_providers,
};
use serde_json::{Value, json};

use crate::engine::{EngineConfig, OpenError, SensorEvent, load_label, open_engine};
use crate::paths::DataPaths;
use crate::sensors::{SensorSink, SensorWorker, SinkClosed};
use crate::settings::{UpdateCheckSetting, read_update_check_setting};
use crate::startup::unix_now_ms;
use crate::store::{LoadSource, PetFile};
use crate::update;

/// Collects what the sensors send, so it can be fed to the engine in order.
#[derive(Default)]
struct CollectSink {
    events: RefCell<Vec<SensorEvent>>,
}

impl SensorSink for CollectSink {
    fn send(&self, event: SensorEvent) -> Result<(), SinkClosed> {
        self.events.borrow_mut().push(event);
        Ok(())
    }
}

/// Runs one diagnose pass with the sources of this machine (idle API and
/// providers resolved from the environment).
pub fn run_system(paths: &DataPaths) -> Result<Value, OpenError> {
    let rules = Rules::default();
    let idle = system_idle_source(std::time::Duration::from_millis(rules.idle_threshold_ms));
    run(paths, rules, idle, system_usage_providers(), unix_now_ms())
}

/// Runs one diagnose pass with the given sources and returns the summary.
///
/// Takes the instance lock, so it refuses to run next to a live app
/// (`OpenError::Startup(AlreadyRunning)`). Saves `pet.json` and, if the
/// providers' cursors changed, `cursors.json`.
pub fn run(
    paths: &DataPaths,
    rules: Rules,
    idle: Box<dyn IdleSource>,
    providers: Vec<Box<dyn UsageProvider>>,
    now_ms: i64,
) -> Result<Value, OpenError> {
    let opened = open_engine(paths, rules.clone(), &EngineConfig::default(), now_ms)?;
    let mut engine = opened.engine;

    let mut worker = SensorWorker::new(idle, &rules, providers, engine.scan_enabled());
    worker.restore_cursors(engine.cursors());

    let sink = CollectSink::default();
    // The sink never closes, so neither call can fail.
    let _ = worker.poll_idle(0, &sink);
    let scanned = engine
        .scan_enabled()
        .load(std::sync::atomic::Ordering::SeqCst);
    let _ = worker.scan_providers(&sink);

    let mut provider_reports = Vec::new();
    let mut token_points = 0_u64;
    let mut idle_report = json!({ "kind": "unavailable", "status": "unavailable" });
    for event in sink.events.take() {
        match event {
            SensorEvent::Activity { observation, idle } => {
                idle_report = json!({
                    "kind": idle.as_str(),
                    "status": activity_label(observation.status),
                });
                engine.apply_sensor(SensorEvent::Activity { observation, idle }, now_ms);
            }
            SensorEvent::Usage(scan) => {
                let earned = engine.apply_sensor(SensorEvent::Usage(scan.clone()), now_ms);
                token_points = token_points.saturating_add(earned);
                provider_reports.push(json!({
                    "name": scan.name,
                    "status": status_json(&scan.status),
                    "files_read": scan.files_read,
                    "skipped_records": scan.skipped_records,
                    "tokens": tokens_json(&scan.usage),
                    "points_earned": earned,
                    "cursors_changed": scan.cursors.is_some(),
                }));
            }
        }
    }

    engine.save_now(now_ms, true);
    let snapshot = engine.snapshot();
    let state = engine.state();

    // A locked save file means the state above is the default, not the
    // player's: report why instead of printing it as if it were real.
    let locked = match &snapshot.storage.pet_load {
        LoadSource::FutureVersion { found } => Some(*found),
        _ => None,
    };
    let pet = match locked {
        Some(_) => Value::Null,
        None => json!({
            "points": state.points,
            "xp": state.xp,
            "level": snapshot.level.level,
            "hunger": state.need(Need::Hunger),
            "happiness": state.need(Need::Happiness),
            "energy": state.need(Need::Energy),
            "token_remainder": state.token_remainder,
            "streak": {
                "ms": snapshot.streak.streak_ms,
                "bonus_percent": snapshot.streak.bonus_percent,
                "away_ms": state.away_ms,
                "phase": phase_label(snapshot.streak.phase),
            },
        }),
    };

    let mut summary = json!({
        "data_dir": paths.dir().display().to_string(),
        "state_load": load_label(&snapshot.storage.pet_load),
        "cursors_load": load_label(&snapshot.storage.cursors_load),
        "read_only": snapshot.storage.read_only,
        "scanned": scanned,
        "idle": idle_report,
        "providers": provider_reports,
        "token_points_earned": token_points,
        "pet": pet,
        "saved": snapshot.storage.last_save_error.is_none() && !snapshot.storage.read_only,
        "save_error": snapshot.storage.last_save_error,
        "update": update_report(paths),
    });
    if let (Some(found), Some(object)) = (locked, summary.as_object_mut()) {
        object.insert(
            "pet_locked".to_owned(),
            json!({
                "reason": "newer_save_version",
                "file_version": found,
                "supported_version": PetFile::SCHEMA_VERSION,
                "message": format!(
                    "pet.json has schema_version {found}, this build supports {}; the file was left untouched and no pet values are shown",
                    PetFile::SCHEMA_VERSION
                ),
            }),
        );
    }
    Ok(summary)
}

/// The update settings, without touching the network: whether background
/// checks are on (`true` for a missing `settings.json`, the default) and the
/// fingerprint of the embedded release key. When `settings.json` is from a
/// newer version, damaged or unreadable, the user's choice is unknown (and
/// checks stay off): `enabled` is `null` and `reason` says why
/// (`newer_settings_version`, `settings_corrupt`, `settings_unreadable`),
/// instead of showing the default as if chosen. Nothing is moved or written.
fn update_report(paths: &DataPaths) -> Value {
    let key_id = update::embedded_keys()
        .ok()
        .and_then(|keys| keys.first().map(update::PublicKey::fingerprint));
    match read_update_check_setting(paths) {
        UpdateCheckSetting::Enabled => json!({ "enabled": true, "key_id": key_id }),
        UpdateCheckSetting::Disabled => json!({ "enabled": false, "key_id": key_id }),
        UpdateCheckSetting::Unknown { reason } => {
            json!({ "enabled": null, "reason": reason, "key_id": key_id })
        }
    }
}

fn phase_label(phase: StreakPhase) -> &'static str {
    match phase {
        StreakPhase::Steady => "steady",
        StreakPhase::Counting => "counting",
        StreakPhase::AtRisk => "at_risk",
        StreakPhase::Away => "away",
    }
}

fn activity_label(status: ActivityStatus) -> &'static str {
    match status {
        ActivityStatus::Active => "active",
        ActivityStatus::Idle => "idle",
        ActivityStatus::Unavailable => "unavailable",
    }
}

fn status_json(status: &ProviderStatus) -> Value {
    match status {
        ProviderStatus::Ok => json!({ "state": "ok" }),
        ProviderStatus::Unavailable(detail) => json!({ "state": "unavailable", "detail": detail }),
        ProviderStatus::Degraded(detail) => json!({ "state": "degraded", "detail": detail }),
    }
}

fn tokens_json(usage: &TokenUsage) -> Value {
    json!({
        "input": usage.input,
        "output": usage.output,
        "cache_write": usage.cache_write,
        "cache_read": usage.cache_read,
    })
}
