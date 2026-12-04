//! Engine, sensor worker and thread behaviour with fake sensors. Everything
//! runs in temporary directories; nothing reads or writes the real
//! `~/.claude`, `~/.codex` or the real data directory.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use pet_app::engine::{
    CareAction, Command, EngineConfig, Message, Opened, ProviderScan, Runtime, RuntimeConfig,
    SensorEvent, open_engine, spawn_engine,
};
use pet_app::paths::DataPaths;
use pet_app::sensors::{SensorConfig, SensorSink, SensorWorker, SinkClosed};
use pet_app::startup::unix_now_ms;
use pet_app::store::{LoadSource, PetFile, PetStore, WindowPosition};
use pet_core::{ActionError, Event, PetState, Rules, TokenUsage, apply};
use pet_sources::{
    ActivityStatus, ClaudeCodeProvider, CursorStateError, IdleError, IdleKind, IdleSource,
    ProviderStatus, ScanReport, UsageProvider,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const T0: i64 = 1_800_000_000_000;
const HOUR_MS: i64 = 3_600_000;

// ---------------------------------------------------------------------------
// Fakes and helpers
// ---------------------------------------------------------------------------

struct FakeIdle {
    readings: VecDeque<Result<Duration, IdleError>>,
    last: Result<Duration, IdleError>,
}

impl FakeIdle {
    fn always(idle: Duration) -> Self {
        Self {
            readings: VecDeque::new(),
            last: Ok(idle),
        }
    }
}

impl IdleSource for FakeIdle {
    fn kind(&self) -> IdleKind {
        IdleKind::Win32
    }

    fn idle_for(&mut self) -> Result<Duration, IdleError> {
        if let Some(reading) = self.readings.pop_front() {
            self.last = reading;
        }
        self.last.clone()
    }
}

/// A provider that reports scripted usage and counts its scans.
struct FakeProvider {
    reports: VecDeque<TokenUsage>,
    scans: Arc<AtomicUsize>,
    cursor: u64,
}

impl FakeProvider {
    fn new(reports: Vec<TokenUsage>) -> (Self, Arc<AtomicUsize>) {
        let scans = Arc::new(AtomicUsize::new(0));
        (
            Self {
                reports: reports.into(),
                scans: Arc::clone(&scans),
                cursor: 0,
            },
            scans,
        )
    }
}

impl UsageProvider for FakeProvider {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn scan(&mut self) -> ScanReport {
        self.scans.fetch_add(1, Ordering::SeqCst);
        match self.reports.pop_front() {
            Some(usage) => {
                self.cursor += 1;
                ScanReport {
                    usage,
                    cursors_changed: true,
                    files_read: 1,
                    ..ScanReport::default()
                }
            }
            None => ScanReport::default(),
        }
    }

    fn export_cursors(&self) -> Value {
        json!({ "scans_credited": self.cursor })
    }

    fn restore_cursors(&mut self, state: &Value) -> Result<(), CursorStateError> {
        self.cursor = state["scans_credited"].as_u64().unwrap_or(0);
        Ok(())
    }
}

#[derive(Default)]
struct VecSink {
    events: RefCell<Vec<SensorEvent>>,
}

impl SensorSink for VecSink {
    fn send(&self, event: SensorEvent) -> Result<(), SinkClosed> {
        self.events.borrow_mut().push(event);
        Ok(())
    }
}

struct ClosedSink;

impl SensorSink for ClosedSink {
    fn send(&self, _event: SensorEvent) -> Result<(), SinkClosed> {
        Err(SinkClosed)
    }
}

fn usage(input: u64, output: u64, cache_write: u64, cache_read: u64) -> TokenUsage {
    TokenUsage {
        input,
        output,
        cache_write,
        cache_read,
    }
}

fn setup() -> (TempDir, DataPaths) {
    let dir = TempDir::new().unwrap();
    let paths = DataPaths::new(dir.path().join("data"));
    (dir, paths)
}

fn config() -> EngineConfig {
    EngineConfig {
        tick_interval: Duration::from_secs(5),
        save_debounce: Duration::from_secs(30),
    }
}

fn open(paths: &DataPaths, now_ms: i64) -> Opened {
    open_engine(paths, Rules::default(), &config(), now_ms).unwrap()
}

fn usage_event(usage: TokenUsage, cursors: Option<Value>) -> SensorEvent {
    SensorEvent::Usage(ProviderScan {
        name: "fake",
        usage,
        status: ProviderStatus::Ok,
        files_read: 1,
        skipped_records: 0,
        cursors,
    })
}

fn sensor(event: SensorEvent) -> Message {
    Message::Sensor(event)
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

/// What the core says `events` are worth, computed independently of the
/// engine.
fn core_points(events: &[Event]) -> (PetState, u64) {
    let rules = Rules::default();
    let mut state = PetState::new(&rules);
    let mut earned = 0;
    for event in events {
        earned += apply(&mut state, &rules, event);
    }
    (state, earned)
}

// ---------------------------------------------------------------------------
// Points
// ---------------------------------------------------------------------------

#[test]
fn activity_readings_become_points() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    let rules = Rules::default();
    let (provider, _) = FakeProvider::new(vec![]);
    let mut worker = SensorWorker::new(
        Box::new(FakeIdle::always(Duration::from_secs(1))),
        &rules,
        vec![Box::new(provider)],
        opened.engine.scan_enabled(),
    );

    // 13 readings, 5 s apart: 60 s of active time, one point.
    let sink = VecSink::default();
    for step in 0..13 {
        worker.poll_idle(step * 5_000, &sink).unwrap();
    }
    for (step, event) in sink.events.take().into_iter().enumerate() {
        let now = T0 + step as i64 * 5_000;
        opened.engine.handle(sensor(event), now);
    }

    assert_eq!(opened.engine.state().points, 1);
    let snapshot = opened.engine.snapshot();
    assert_eq!(snapshot.points, 1);
    assert_eq!(snapshot.activity, ActivityStatus::Active);
    assert_eq!(snapshot.idle_kind, Some(IdleKind::Win32));
}

#[test]
fn idle_readings_earn_nothing() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    let rules = Rules::default();
    let mut worker = SensorWorker::new(
        Box::new(FakeIdle::always(Duration::from_secs(600))),
        &rules,
        vec![],
        opened.engine.scan_enabled(),
    );
    let sink = VecSink::default();
    for step in 0..30 {
        worker.poll_idle(step * 5_000, &sink).unwrap();
    }
    for event in sink.events.take() {
        opened.engine.handle(sensor(event), T0);
    }
    assert_eq!(opened.engine.state().points, 0);
    assert_eq!(opened.engine.snapshot().activity, ActivityStatus::Idle);
}

/// Polls `worker` for readings `from..to` (5 s apart) and hands every event to
/// the engine at the fixed wall-clock time `T0`, so needs do not decay.
fn run_readings(opened: &mut Opened, worker: &mut SensorWorker, from: i64, to: i64) {
    let sink = VecSink::default();
    for step in from..to {
        worker.poll_idle(step * 5_000, &sink).unwrap();
    }
    for event in sink.events.take() {
        opened.engine.handle(sensor(event), T0);
    }
}

/// 13 active readings (1 s idle), then idleness for as long as polled.
fn active_then_idle() -> FakeIdle {
    let active = (0..13).map(|_| Ok(Duration::from_secs(1)));
    let idle = (0..400).map(|_| Ok(Duration::from_secs(600)));
    FakeIdle {
        readings: active.chain(idle).collect(),
        last: Ok(Duration::from_secs(600)),
    }
}

#[test]
fn input_activity_builds_a_streak_and_the_snapshot_shows_the_multiplier() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    let rules = Rules::default();
    let mut worker = SensorWorker::new(
        Box::new(FakeIdle::always(Duration::from_secs(1))),
        &rules,
        vec![],
        opened.engine.scan_enabled(),
    );

    // 13 readings: 12 samples, 60 s of input.
    run_readings(&mut opened, &mut worker, 0, 13);
    let streak = opened.engine.snapshot().streak;
    assert_eq!(streak.streak_ms, 60_000);
    assert_eq!(streak.bonus_percent, 0);
    assert_eq!(streak.next_tier_ms, Some(900_000));
    assert_eq!(streak.phase, pet_core::StreakPhase::Steady);

    // 181 readings in all: 900 s of input reaches the first tier.
    run_readings(&mut opened, &mut worker, 13, 181);
    let streak = opened.engine.snapshot().streak;
    assert_eq!(streak.streak_ms, 900_000);
    assert_eq!(streak.bonus_percent, 25);
    assert_eq!(streak.next_tier_ms, Some(1_800_000));
}

#[test]
fn a_long_idle_spell_breaks_the_streak_and_then_stops_dirtying_the_pet() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    let rules = Rules::default();
    let mut worker = SensorWorker::new(
        Box::new(active_then_idle()),
        &rules,
        vec![],
        opened.engine.scan_enabled(),
    );

    run_readings(&mut opened, &mut worker, 0, 13);
    assert_eq!(opened.engine.snapshot().streak.streak_ms, 60_000);

    // The last active sample left 1 s away; 59 idle samples add 295 s.
    run_readings(&mut opened, &mut worker, 13, 13 + 59);
    assert_eq!(opened.engine.snapshot().streak.streak_ms, 60_000);
    assert_eq!(
        opened.engine.snapshot().streak.phase,
        pet_core::StreakPhase::AtRisk
    );
    run_readings(&mut opened, &mut worker, 13 + 59, 13 + 61);
    let snapshot = opened.engine.snapshot();
    assert_eq!(snapshot.streak.streak_ms, 0);
    assert_eq!(snapshot.streak.phase, pet_core::StreakPhase::Away);

    // Once capped, more idle samples change nothing worth saving.
    opened.engine.save_now(T0, true);
    assert!(!opened.engine.is_dirty());
    let settled = opened.engine.state().clone();
    run_readings(&mut opened, &mut worker, 13 + 61, 13 + 161);
    assert_eq!(opened.engine.state(), &settled);
    assert!(!opened.engine.is_dirty());
}

#[test]
fn a_token_scan_restarts_the_break_countdown() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    let rules = Rules::default();
    let mut worker = SensorWorker::new(
        Box::new(active_then_idle()),
        &rules,
        vec![],
        opened.engine.scan_enabled(),
    );
    run_readings(&mut opened, &mut worker, 0, 13 + 55);
    assert_eq!(opened.engine.state().away_ms, 276_000);

    opened
        .engine
        .handle(sensor(usage_event(usage(1_000, 0, 0, 0), None)), T0);
    let snapshot = opened.engine.snapshot();
    assert_eq!(opened.engine.state().away_ms, 0);
    assert_eq!(snapshot.streak.streak_ms, 60_000);
    assert_eq!(snapshot.streak.phase, pet_core::StreakPhase::Steady);
}

#[test]
fn token_usage_becomes_points_by_the_core_rule() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    let counts = usage(10_000, 2_000, 0, 5_000);

    let earned = opened.engine.apply_sensor(usage_event(counts, None), T0);

    let (expected_state, expected) = core_points(&[Event::TokenUsage(counts)]);
    assert_eq!(earned, expected);
    assert_eq!(earned, 12);
    assert_eq!(opened.engine.state().points, expected_state.points);
    assert_eq!(
        opened.engine.state().token_remainder,
        expected_state.token_remainder
    );
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[test]
fn feed_without_points_is_refused_and_changes_nothing() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    let before = opened.engine.state().clone();

    opened.engine.handle(Message::Command(Command::Feed), T0);

    assert_eq!(opened.engine.state(), &before);
    let action = opened.engine.snapshot().last_action.unwrap();
    assert_eq!(action.seq, 1);
    assert_eq!(action.action, CareAction::Feed);
    assert!(matches!(
        action.result,
        Err(ActionError::InsufficientPoints { .. })
    ));
}

#[test]
fn commands_spend_points_and_restore_needs() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    // 5 hours pass: hunger 100 - 4*5 = 80, happiness 100 - 3*5 = 85,
    // energy 100 - 2*5 = 90.
    let now = T0 + 5 * HOUR_MS;
    opened
        .engine
        .handle(sensor(usage_event(usage(30_000, 0, 0, 0), None)), now);
    assert_eq!(opened.engine.state().points, 30);

    opened.engine.handle(Message::Command(Command::Feed), now);
    opened.engine.handle(Message::Command(Command::Play), now);
    opened.engine.handle(Message::Command(Command::Rest), now);

    let snapshot = opened.engine.snapshot();
    assert_eq!(snapshot.points, 0);
    assert_eq!(snapshot.xp, 30);
    assert_eq!(snapshot.hunger, 100);
    assert_eq!(snapshot.happiness, 100);
    assert_eq!(snapshot.energy, 100);
    let action = snapshot.last_action.unwrap();
    assert_eq!(action.seq, 3);
    assert_eq!(action.action, CareAction::Rest);
    assert!(action.result.is_ok());
}

#[test]
fn time_passing_between_messages_decays_the_needs() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    opened.engine.tick(T0 + 10 * HOUR_MS);
    let snapshot = opened.engine.snapshot();
    assert_eq!(snapshot.hunger, 60);
    assert_eq!(snapshot.happiness, 70);
    assert_eq!(snapshot.energy, 80);
}

#[test]
fn a_clock_that_went_backwards_changes_nothing() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    let before = opened.engine.state().clone();

    opened.engine.tick(T0 - 5 * HOUR_MS);
    assert_eq!(opened.engine.state(), &before);

    // The new anchor is the earlier time: only the span after it counts.
    opened.engine.tick(T0 - 4 * HOUR_MS);
    assert_eq!(opened.engine.snapshot().hunger, 96);
}

#[test]
fn window_position_is_kept_and_non_finite_values_are_ignored() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    let position = WindowPosition { x: 40.0, y: 80.5 };

    opened
        .engine
        .handle(Message::Command(Command::SetWindowPosition(position)), T0);
    opened.engine.handle(
        Message::Command(Command::SetWindowPosition(WindowPosition {
            x: f32::NAN,
            y: 1.0,
        })),
        T0,
    );
    assert_eq!(opened.engine.snapshot().window_position, Some(position));

    opened.engine.save_now(T0 + 1_000, false);
    let mut store = PetStore::new(paths.pet_file());
    let loaded = store
        .load(T0, || {
            PetFile::new(&PetState::new(&Rules::default()), T0, None)
        })
        .unwrap();
    assert_eq!(loaded.document.window_position, Some(position));
}

// ---------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------

#[test]
fn changes_are_saved_only_once_the_debounce_is_due() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);

    opened
        .engine
        .handle(sensor(usage_event(usage(5_000, 0, 0, 0), None)), T0 + 1_000);
    assert!(opened.engine.is_dirty());
    assert!(!paths.pet_file().exists(), "saved before the debounce");

    opened.engine.tick(T0 + 29_000);
    assert!(!paths.pet_file().exists());

    opened.engine.tick(T0 + 31_000);
    assert!(!opened.engine.is_dirty());
    assert_eq!(read_json(&paths.pet_file())["pet"]["points"], 5);
    assert_eq!(
        opened.engine.snapshot().storage.last_saved_at_ms,
        Some(T0 + 31_000)
    );
}

#[test]
fn needs_decay_alone_does_not_cause_writes() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    for step in 1..=20 {
        opened.engine.tick(T0 + step * 30_000);
    }
    assert!(!paths.pet_file().exists());
}

#[test]
fn the_debounce_is_clamped_to_sixty_seconds() {
    let (_dir, paths) = setup();
    let config = EngineConfig {
        tick_interval: Duration::from_secs(5),
        save_debounce: Duration::from_secs(3_600),
    };
    let mut opened = open_engine(&paths, Rules::default(), &config, T0).unwrap();
    opened
        .engine
        .handle(sensor(usage_event(usage(5_000, 0, 0, 0), None)), T0);
    opened.engine.tick(T0 + 61_000);
    assert!(paths.pet_file().exists());
}

#[test]
fn cursors_and_pet_are_written_in_the_same_step() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);

    opened.engine.handle(
        sensor(usage_event(
            usage(10_000, 0, 0, 0),
            Some(json!({ "scans_credited": 1 })),
        )),
        T0 + 1_000,
    );
    assert!(!paths.cursors_file().exists(), "cursors written early");
    assert!(!paths.pet_file().exists());

    opened.engine.tick(T0 + 31_000);
    let cursors = read_json(&paths.cursors_file());
    assert_eq!(cursors["providers"]["fake"]["scans_credited"], 1);
    assert_eq!(read_json(&paths.pet_file())["pet"]["points"], 10);
}

#[test]
fn a_failed_save_keeps_the_state_and_is_retried() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    // A directory where the temporary file must go makes every save fail.
    let blocker = paths.dir().join("pet.json.tmp");
    fs::create_dir(&blocker).unwrap();

    opened
        .engine
        .handle(sensor(usage_event(usage(7_000, 0, 0, 0), None)), T0);
    opened.engine.tick(T0 + 31_000);
    let snapshot = opened.engine.snapshot();
    assert!(snapshot.storage.last_save_error.is_some());
    assert_eq!(snapshot.points, 7, "state must survive a failed save");
    assert!(opened.engine.is_dirty());

    fs::remove_dir(&blocker).unwrap();
    opened.engine.tick(T0 + 62_000);
    assert!(opened.engine.snapshot().storage.last_save_error.is_none());
    assert_eq!(read_json(&paths.pet_file())["pet"]["points"], 7);
}

#[test]
fn a_failed_pet_save_does_not_advance_the_cursors() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    fs::create_dir(paths.dir().join("pet.json.tmp")).unwrap();

    opened.engine.handle(
        sensor(usage_event(
            usage(10_000, 0, 0, 0),
            Some(json!({ "scans_credited": 1 })),
        )),
        T0,
    );
    opened.engine.tick(T0 + 31_000);

    // Crediting without remembering would lose the usage on a crash; the
    // other order may only ever double-credit. The cursors wait for the pet.
    assert!(!paths.cursors_file().exists());
}

#[test]
fn save_now_writes_the_pet_even_when_nothing_changed() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    opened.engine.save_now(T0 + 5_000, true);
    assert_eq!(read_json(&paths.pet_file())["saved_at"], T0 + 5_000);
}

#[test]
fn save_now_command_writes_pet_and_cursors_without_waiting_for_the_debounce() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);

    opened.engine.handle(
        sensor(usage_event(
            usage(10_000, 0, 0, 0),
            Some(json!({ "scans_credited": 1 })),
        )),
        T0 + 1_000,
    );
    assert!(opened.engine.is_dirty());
    assert!(!paths.pet_file().exists(), "saved before it was asked to");

    opened
        .engine
        .handle(Message::Command(Command::SaveNow), T0 + 2_000);

    assert!(!opened.engine.is_dirty());
    assert_eq!(read_json(&paths.pet_file())["pet"]["points"], 10);
    assert_eq!(
        read_json(&paths.cursors_file())["providers"]["fake"]["scans_credited"],
        1
    );
    let snapshot = opened.engine.snapshot();
    assert_eq!(snapshot.storage.last_saved_at_ms, Some(T0 + 2_000));
    assert!(snapshot.storage.last_save_error.is_none());
}

#[test]
fn save_now_command_after_a_care_action_and_a_move_saves_both() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    opened
        .engine
        .handle(sensor(usage_event(usage(20_000, 0, 0, 0), None)), T0);
    opened.engine.tick(T0 + 31_000); // the points reach the disk through the debounce

    let position = WindowPosition { x: 12.0, y: 34.0 };
    opened
        .engine
        .handle(Message::Command(Command::Feed), T0 + 32_000);
    opened.engine.handle(
        Message::Command(Command::SetWindowPosition(position)),
        T0 + 32_000,
    );
    assert_eq!(
        read_json(&paths.pet_file())["pet"]["points"],
        20,
        "still debounced"
    );

    opened
        .engine
        .handle(Message::Command(Command::SaveNow), T0 + 32_500);
    let saved = read_json(&paths.pet_file());
    assert_eq!(saved["pet"]["points"], 10);
    assert_eq!(saved["window_position"]["x"], 12.0);
    assert_eq!(saved["window_position"]["y"], 34.0);
}

#[test]
fn save_now_command_with_nothing_unsaved_writes_nothing() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    opened
        .engine
        .handle(Message::Command(Command::SaveNow), T0 + 5_000);
    assert!(!paths.pet_file().exists());
    assert!(!paths.cursors_file().exists());
    // The request does not linger: a later change still waits for the debounce.
    opened
        .engine
        .handle(sensor(usage_event(usage(5_000, 0, 0, 0), None)), T0 + 6_000);
    assert!(!paths.pet_file().exists());
}

#[test]
fn save_now_command_in_read_only_mode_leaves_the_newer_file_alone() {
    let (_dir, paths) = setup();
    fs::create_dir_all(paths.dir()).unwrap();
    let future = br#"{"schema_version": 99}"#;
    fs::write(paths.pet_file(), future).unwrap();

    let mut opened = open(&paths, T0);
    opened
        .engine
        .handle(sensor(usage_event(usage(5_000, 0, 0, 0), None)), T0);
    opened
        .engine
        .handle(Message::Command(Command::SaveNow), T0 + 1_000);
    assert_eq!(fs::read(paths.pet_file()).unwrap(), future);
    assert!(opened.engine.snapshot().storage.last_save_error.is_none());
}

#[test]
fn save_now_command_on_a_failing_disk_keeps_the_state_and_retries_later() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    let blocker = paths.dir().join("pet.json.tmp");
    fs::create_dir(&blocker).unwrap();

    opened
        .engine
        .handle(sensor(usage_event(usage(7_000, 0, 0, 0), None)), T0);
    opened
        .engine
        .handle(Message::Command(Command::SaveNow), T0 + 1_000);
    let snapshot = opened.engine.snapshot();
    assert!(snapshot.storage.last_save_error.is_some());
    assert_eq!(snapshot.points, 7);
    assert!(opened.engine.is_dirty());

    fs::remove_dir(&blocker).unwrap();
    opened.engine.tick(T0 + 32_000);
    assert_eq!(read_json(&paths.pet_file())["pet"]["points"], 7);
}

// ---------------------------------------------------------------------------
// Cursors follow the engine, never the scan
// ---------------------------------------------------------------------------

#[test]
fn a_scan_that_cannot_reach_the_engine_leaves_no_trace() {
    let (_dir, paths) = setup();
    let opened = open(&paths, T0);
    let rules = Rules::default();
    let (provider, scans) = FakeProvider::new(vec![usage(10_000, 0, 0, 0)]);
    let mut worker = SensorWorker::new(
        Box::new(FakeIdle::always(Duration::ZERO)),
        &rules,
        vec![Box::new(provider)],
        opened.engine.scan_enabled(),
    );

    // The engine is gone: the send fails and the worker reports it.
    assert_eq!(worker.scan_providers(&ClosedSink), Err(SinkClosed));
    assert_eq!(scans.load(Ordering::SeqCst), 1);

    // Nothing was credited and nothing was remembered.
    assert_eq!(opened.engine.state().points, 0);
    assert!(!paths.cursors_file().exists());
    assert!(!paths.pet_file().exists());
    drop(opened);
    assert!(!paths.cursors_file().exists());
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

/// One real session of the engine: opens, restores, scans a Claude Code
/// provider through the sensor worker and feeds the engine. Returns the
/// engine (still holding its lock) and the whole points the scan earned.
fn real_scan(paths: &DataPaths, config_dir: &Path, now_ms: i64) -> (Opened, u64) {
    let mut opened = open(paths, now_ms);
    let rules = Rules::default();
    let mut worker = SensorWorker::new(
        Box::new(FakeIdle::always(Duration::from_secs(600))),
        &rules,
        vec![Box::new(ClaudeCodeProvider::new(Some(
            config_dir.to_path_buf(),
        )))],
        opened.engine.scan_enabled(),
    );
    worker.restore_cursors(opened.engine.cursors());
    let sink = VecSink::default();
    worker.scan_providers(&sink).unwrap();
    let mut earned = 0;
    for event in sink.events.take() {
        let before = opened.engine.state().points;
        opened.engine.handle(sensor(event), now_ms);
        earned += opened.engine.state().points - before;
    }
    (opened, earned)
}

#[test]
fn a_crash_before_the_save_credits_the_usage_exactly_once() {
    let (dir, paths) = setup();
    let config_dir = dir.path().join("claude");
    let session = config_dir.join("projects").join("p").join("s.jsonl");
    fs::create_dir_all(session.parent().unwrap()).unwrap();
    fs::write(&session, claude_line("old", 50_000, 0)).unwrap();

    // First run: the existing history is only a baseline.
    let (mut first, earned) = real_scan(&paths, &config_dir, T0);
    assert_eq!(earned, 0);
    first.engine.save_now(T0 + 1_000, true);
    drop(first);
    let cursors_after_baseline = fs::read(paths.cursors_file()).unwrap();

    // New usage arrives while the app is closed; the next run reads it, the
    // engine accepts it, and the process dies before the debounced save.
    append(&session, &claude_line("new", 12_000, 0));
    let (crashed, earned) = real_scan(&paths, &config_dir, T0 + 60_000);
    assert_eq!(earned, 12);
    assert!(crashed.engine.is_dirty());
    drop(crashed); // no save_now: a crash

    assert_eq!(
        fs::read(paths.cursors_file()).unwrap(),
        cursors_after_baseline,
        "the cursor moved although the engine never saved"
    );
    assert_eq!(read_json(&paths.pet_file())["pet"]["points"], 0);

    // The run after the crash reads the same usage again and credits it once.
    let (mut recovered, earned) = real_scan(&paths, &config_dir, T0 + 120_000);
    assert_eq!(earned, 12);
    recovered.engine.save_now(T0 + 121_000, false);
    drop(recovered);
    assert_eq!(read_json(&paths.pet_file())["pet"]["points"], 12);

    let (_last, earned) = real_scan(&paths, &config_dir, T0 + 180_000);
    assert_eq!(earned, 0);
}

#[test]
fn a_newer_cursors_file_stops_scanning_and_is_never_touched() {
    let (_dir, paths) = setup();
    fs::create_dir_all(paths.dir()).unwrap();
    let future = br#"{"schema_version": 99, "providers": {}}"#;
    fs::write(paths.cursors_file(), future).unwrap();

    let mut opened = open(&paths, T0);
    assert!(!opened.engine.scan_enabled().load(Ordering::SeqCst));
    assert!(opened.engine.snapshot().storage.read_only);

    let (provider, scans) = FakeProvider::new(vec![usage(10_000, 0, 0, 0)]);
    let mut worker = SensorWorker::new(
        Box::new(FakeIdle::always(Duration::ZERO)),
        &Rules::default(),
        vec![Box::new(provider)],
        opened.engine.scan_enabled(),
    );
    worker.restore_cursors(opened.engine.cursors());
    let sink = VecSink::default();
    worker.scan_providers(&sink).unwrap();
    assert_eq!(scans.load(Ordering::SeqCst), 0, "a provider was scanned");
    assert!(sink.events.borrow().is_empty());

    // Even a usage event that slips through is not credited or stored.
    let earned = opened.engine.apply_sensor(
        usage_event(usage(10_000, 0, 0, 0), Some(json!({ "x": 1 }))),
        T0,
    );
    assert_eq!(earned, 0);
    opened.engine.save_now(T0 + 1_000, true);
    assert_eq!(fs::read(paths.cursors_file()).unwrap(), future);
}

#[test]
fn a_newer_pet_file_stops_scanning_and_saving() {
    let (_dir, paths) = setup();
    fs::create_dir_all(paths.dir()).unwrap();
    let future = br#"{"schema_version": 99}"#;
    fs::write(paths.pet_file(), future).unwrap();

    let mut opened = open(&paths, T0);
    assert!(matches!(
        opened.engine.snapshot().storage.pet_load,
        LoadSource::FutureVersion { found: 99 }
    ));
    assert!(!opened.engine.scan_enabled().load(Ordering::SeqCst));

    // Activity still plays in memory, but nothing is written.
    opened
        .engine
        .handle(sensor(usage_event(usage(5_000, 0, 0, 0), None)), T0);
    opened.engine.save_now(T0 + 60_000, true);
    assert_eq!(fs::read(paths.pet_file()).unwrap(), future);
    assert!(opened.engine.snapshot().storage.last_save_error.is_none());
    assert!(!opened.engine.is_dirty());
}

#[test]
fn restoring_cursors_hands_each_provider_its_own_entry() {
    let (_dir, paths) = setup();
    fs::create_dir_all(paths.dir()).unwrap();
    fs::write(
        paths.cursors_file(),
        br#"{"schema_version": 1, "providers": {"fake": {"scans_credited": 7}}}"#,
    )
    .unwrap();
    let opened = open(&paths, T0);

    let (provider, _) = FakeProvider::new(vec![usage(1, 0, 0, 0)]);
    let mut worker = SensorWorker::new(
        Box::new(FakeIdle::always(Duration::ZERO)),
        &Rules::default(),
        vec![Box::new(provider)],
        opened.engine.scan_enabled(),
    );
    worker.restore_cursors(opened.engine.cursors());
    let sink = VecSink::default();
    worker.scan_providers(&sink).unwrap();

    let events = sink.events.take();
    let SensorEvent::Usage(scan) = &events[0] else {
        panic!("expected a usage event");
    };
    // 7 restored + 1 scan.
    assert_eq!(scan.cursors, Some(json!({ "scans_credited": 8 })));
}

// ---------------------------------------------------------------------------
// Threads
// ---------------------------------------------------------------------------

fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_engine_thread_applies_sensors_and_commands_and_saves_on_exit() {
    let (_dir, paths) = setup();
    let (provider, _) = FakeProvider::new(vec![usage(25_000, 0, 0, 0)]);
    let runtime = Runtime::start(
        &paths,
        Rules::default(),
        Box::new(FakeIdle::always(Duration::from_secs(1))),
        vec![Box::new(provider)],
        RuntimeConfig {
            engine: EngineConfig {
                tick_interval: Duration::from_millis(20),
                save_debounce: Duration::from_secs(30),
            },
            sensors: SensorConfig {
                idle_interval: Duration::from_millis(20),
                scan_interval: Duration::from_millis(20),
            },
        },
    )
    .unwrap();

    wait_for("the usage to be credited", || {
        runtime.snapshot().points >= 25
    });
    assert_eq!(runtime.snapshot().idle_kind, Some(IdleKind::Win32));
    assert_eq!(runtime.snapshot().providers[0].name, "fake");

    runtime.engine().send(Command::Feed).unwrap();
    runtime
        .engine()
        .send(Command::SetWindowPosition(WindowPosition {
            x: 3.0,
            y: 4.0,
        }))
        .unwrap();
    wait_for("the feed result", || {
        runtime.snapshot().last_action.is_some()
    });
    wait_for("the window position", || {
        runtime.snapshot().window_position.is_some()
    });
    assert!(runtime.snapshot().last_action.unwrap().result.is_ok());

    // Far below the debounce: only the exit save can have written the file.
    assert!(!paths.pet_file().exists());
    runtime.shutdown();

    let saved = read_json(&paths.pet_file());
    assert_eq!(saved["pet"]["xp"], 10);
    assert!(saved["pet"]["points"].as_u64().unwrap() >= 15);
    assert_eq!(saved["window_position"]["x"], 3.0);
    let cursors = read_json(&paths.cursors_file());
    assert_eq!(cursors["providers"]["fake"]["scans_credited"], 1);
}

#[test]
fn the_runtime_releases_the_instance_lock_on_shutdown() {
    let (_dir, paths) = setup();
    let start = |paths: &DataPaths| {
        Runtime::start(
            paths,
            Rules::default(),
            Box::new(FakeIdle::always(Duration::ZERO)),
            vec![],
            RuntimeConfig::default(),
        )
    };
    let first = start(&paths).unwrap();
    assert!(start(&paths).is_err(), "a second instance got the lock");
    first.shutdown();
    start(&paths).unwrap().shutdown();
}

#[test]
fn a_panic_while_handling_a_message_does_not_stop_the_engine() {
    let (_dir, paths) = setup();
    let opened = open(&paths, T0);
    let calls = Arc::new(AtomicUsize::new(0));
    let clock_calls = Arc::clone(&calls);
    let handle = spawn_engine(opened.engine, Duration::from_secs(3_600), move || {
        // The second reading of the clock blows up.
        if clock_calls.fetch_add(1, Ordering::SeqCst) == 1 {
            panic!("simulated failure");
        }
        T0
    });

    let a = WindowPosition { x: 1.0, y: 1.0 };
    let b = WindowPosition { x: 2.0, y: 2.0 };
    let c = WindowPosition { x: 3.0, y: 3.0 };
    handle.send(Command::SetWindowPosition(a)).unwrap();
    handle.send(Command::SetWindowPosition(b)).unwrap(); // panics
    handle.send(Command::SetWindowPosition(c)).unwrap();
    wait_for("the third command", || {
        handle.snapshot().window_position == Some(c)
    });
    handle.shutdown().unwrap();
    assert_eq!(read_json(&paths.pet_file())["window_position"]["x"], 3.0);
}

#[test]
fn dropping_the_handle_stops_the_thread() {
    let (_dir, paths) = setup();
    let opened = open(&paths, T0);
    let stopped = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stopped);
    let handle = spawn_engine(opened.engine, Duration::from_millis(10), move || {
        flag.store(true, Ordering::SeqCst);
        unix_now_ms()
    });
    wait_for("a tick", || stopped.load(Ordering::SeqCst));
    drop(handle);
    // The final save ran, so the file exists.
    assert!(paths.pet_file().exists());
}

// ---------------------------------------------------------------------------
// Panic recovery keeps points and cursors in step
// ---------------------------------------------------------------------------

/// Panics once on the first time the engine reaches `point`.
fn panic_once_at(point: &'static str) -> impl FnMut(&'static str) + Send + 'static {
    let armed = Arc::new(AtomicBool::new(true));
    move |reached| {
        if reached == point && armed.swap(false, Ordering::SeqCst) {
            panic!("simulated failure at {point}");
        }
    }
}

fn credited_scan() -> Message {
    sensor(usage_event(
        usage(12_000, 0, 0, 0),
        Some(json!({ "scans_credited": 1 })),
    ))
}

#[test]
fn a_panic_while_applying_usage_rolls_back_points_cursors_and_flags() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    opened
        .engine
        .set_fault_probe(panic_once_at("usage_applied"));

    // The points and the cursors are already applied when the panic hits.
    opened.engine.process(credited_scan(), T0);
    assert_eq!(opened.engine.state().points, 0);
    assert!(opened.engine.cursors().providers.is_empty());
    assert!(!opened.engine.is_dirty());
    assert!(opened.engine.snapshot().providers.is_empty());

    // Nothing half-applied is ever written.
    opened.engine.process_tick(T0 + 31_000);
    assert!(!paths.cursors_file().exists());
    assert!(!paths.pet_file().exists());

    // The same scan arriving again is credited once, with its cursors.
    opened.engine.process(credited_scan(), T0 + 32_000);
    assert_eq!(opened.engine.state().points, 12);
    assert_eq!(read_json(&paths.pet_file())["pet"]["points"], 12);
    assert_eq!(
        read_json(&paths.cursors_file())["providers"]["fake"]["scans_credited"],
        1
    );
}

#[test]
fn a_panic_after_the_save_does_not_undo_the_credited_state() {
    let (_dir, paths) = setup();
    let mut opened = open(&paths, T0);
    opened.engine.set_fault_probe(panic_once_at("publish"));

    // The debounce is due, so the save succeeds and then the publish panics.
    opened.engine.process(credited_scan(), T0 + 31_000);
    assert_eq!(opened.engine.state().points, 12, "state was rolled back");
    assert!(!opened.engine.is_dirty());
    assert_eq!(read_json(&paths.pet_file())["pet"]["points"], 12);
    assert_eq!(
        read_json(&paths.cursors_file())["providers"]["fake"]["scans_credited"],
        1
    );

    // The next publication shows the credited state.
    opened.engine.process_tick(T0 + 32_000);
    assert_eq!(opened.engine.snapshot().points, 12);
}

/// Advances its cursor on every scan, then panics on the `panic_on`-th.
struct PanickyProvider {
    cursor: u64,
    panic_on: usize,
    scans: Arc<AtomicUsize>,
}

impl PanickyProvider {
    fn new(panic_on: usize) -> (Self, Arc<AtomicUsize>) {
        let scans = Arc::new(AtomicUsize::new(0));
        (
            Self {
                cursor: 0,
                panic_on,
                scans: Arc::clone(&scans),
            },
            scans,
        )
    }
}

impl UsageProvider for PanickyProvider {
    fn name(&self) -> &'static str {
        "panicky"
    }

    fn scan(&mut self) -> ScanReport {
        let n = self.scans.fetch_add(1, Ordering::SeqCst) + 1;
        self.cursor += 1; // in place, like the real cursor book
        if n == self.panic_on {
            panic!("simulated provider failure");
        }
        ScanReport {
            usage: usage(1_000, 0, 0, 0),
            cursors_changed: true,
            ..ScanReport::default()
        }
    }

    fn export_cursors(&self) -> Value {
        json!({ "n": self.cursor })
    }

    fn restore_cursors(&mut self, state: &Value) -> Result<(), CursorStateError> {
        self.cursor = state["n"].as_u64().unwrap_or(0);
        Ok(())
    }
}

fn scan_cursors(event: &SensorEvent) -> (ProviderStatus, Option<Value>) {
    let SensorEvent::Usage(scan) = event else {
        panic!("expected a usage event");
    };
    (scan.status.clone(), scan.cursors.clone())
}

#[test]
fn a_provider_that_panics_is_rebuilt_from_the_cursors_the_engine_accepted() {
    let (_dir, paths) = setup();
    let opened = open(&paths, T0);
    let (provider, scans) = PanickyProvider::new(2);
    let mut worker = SensorWorker::new(
        Box::new(FakeIdle::always(Duration::ZERO)),
        &Rules::default(),
        vec![Box::new(provider)],
        opened.engine.scan_enabled(),
    );
    let sink = VecSink::default();
    for _ in 0..3 {
        worker.scan_providers(&sink).unwrap();
    }
    let events = sink.events.take();

    assert_eq!(scan_cursors(&events[0]).1, Some(json!({ "n": 1 })));
    // The panicking scan reports a warning and no cursors.
    let (status, cursors) = scan_cursors(&events[1]);
    assert!(matches!(status, ProviderStatus::Degraded(_)));
    assert_eq!(cursors, None);
    // The half-advanced cursor (2) was thrown away: the next scan continues
    // from what the engine accepted (1), not from the poisoned book (3).
    let (status, cursors) = scan_cursors(&events[2]);
    assert_eq!(status, ProviderStatus::Ok);
    assert_eq!(cursors, Some(json!({ "n": 2 })));
    assert_eq!(scans.load(Ordering::SeqCst), 3);
}

#[test]
fn a_provider_that_panics_without_accepted_cursors_is_switched_off() {
    let (_dir, paths) = setup();
    let opened = open(&paths, T0);
    let (provider, scans) = PanickyProvider::new(1);
    let mut worker = SensorWorker::new(
        Box::new(FakeIdle::always(Duration::ZERO)),
        &Rules::default(),
        vec![Box::new(provider)],
        opened.engine.scan_enabled(),
    );
    let sink = VecSink::default();
    for _ in 0..3 {
        worker.scan_providers(&sink).unwrap();
    }

    assert_eq!(scans.load(Ordering::SeqCst), 1, "scanned after the panic");
    for event in sink.events.take() {
        let (status, cursors) = scan_cursors(&event);
        assert!(matches!(status, ProviderStatus::Degraded(_)));
        assert_eq!(cursors, None);
    }
}

#[test]
fn a_panicking_provider_restored_from_disk_goes_back_to_the_stored_cursors() {
    let (_dir, paths) = setup();
    fs::create_dir_all(paths.dir()).unwrap();
    fs::write(
        paths.cursors_file(),
        br#"{"schema_version": 1, "providers": {"panicky": {"n": 5}}}"#,
    )
    .unwrap();
    let opened = open(&paths, T0);
    let (provider, _) = PanickyProvider::new(1);
    let mut worker = SensorWorker::new(
        Box::new(FakeIdle::always(Duration::ZERO)),
        &Rules::default(),
        vec![Box::new(provider)],
        opened.engine.scan_enabled(),
    );
    worker.restore_cursors(opened.engine.cursors());
    let sink = VecSink::default();
    worker.scan_providers(&sink).unwrap();
    worker.scan_providers(&sink).unwrap();

    let events = sink.events.take();
    assert!(matches!(
        scan_cursors(&events[0]).0,
        ProviderStatus::Degraded(_)
    ));
    // Rebuilt from the stored `n: 5`, then one scan: 6 (not 7).
    assert_eq!(scan_cursors(&events[1]).1, Some(json!({ "n": 6 })));
}
