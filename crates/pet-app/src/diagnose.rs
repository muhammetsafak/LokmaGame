//! `virtualgame --diagnose`: the whole pipeline without a window.
//!
//! Loads the state, reads the idle time once, scans every provider once,
//! feeds the results through the real engine, saves, and returns a JSON
//! summary. QA and the plan acceptance run it against temporary directories
//! (`VIRTUALGAME_DATA_DIR`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`).
//!
//! The summary never contains record contents, only counts, statuses and
//! paths.

use std::cell::RefCell;

use pet_core::{Need, Rules, TokenUsage};
use pet_sources::{
    ActivityStatus, IdleSource, ProviderStatus, UsageProvider, system_idle_source,
    system_usage_providers,
};
use serde_json::{Value, json};

use crate::engine::{EngineConfig, OpenError, SensorEvent, load_label, open_engine};
use crate::paths::DataPaths;
use crate::sensors::{SensorSink, SensorWorker, SinkClosed};
use crate::startup::unix_now_ms;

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

    Ok(json!({
        "data_dir": paths.dir().display().to_string(),
        "state_load": load_label(&snapshot.storage.pet_load),
        "cursors_load": load_label(&snapshot.storage.cursors_load),
        "read_only": snapshot.storage.read_only,
        "scanned": scanned,
        "idle": idle_report,
        "providers": provider_reports,
        "token_points_earned": token_points,
        "pet": {
            "points": state.points,
            "xp": state.xp,
            "level": snapshot.level.level,
            "hunger": state.need(Need::Hunger),
            "happiness": state.need(Need::Happiness),
            "energy": state.need(Need::Energy),
            "token_remainder": state.token_remainder,
        },
        "saved": snapshot.storage.last_save_error.is_none() && !snapshot.storage.read_only,
        "save_error": snapshot.storage.last_save_error,
    }))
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
