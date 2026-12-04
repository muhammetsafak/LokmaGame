//! The engine: the single owner of the pet's state.
//!
//! Sensors (activity, token usage) and the UI (care commands, window
//! position) never touch the state; they send messages over one channel and
//! the engine applies them in arrival order. The engine publishes an immutable
//! [`Snapshot`] after every change for the UI to draw.
//!
//! # Persistence
//!
//! Dirty state is saved at most once per `save_debounce` (never more than 60
//! seconds apart) and once more on exit. `pet.json` and `cursors.json` are
//! written in the same step, the pet first: the cursors the sensors report
//! travel inside the message that carries the usage, so they reach disk only
//! after the engine has accepted that usage and together with the points it
//! earned. A crash before the save loses both (the usage is read again from
//! the old cursors, credited once); a crash between the two writes can credit
//! that one scan twice. Writing in the other order could silently lose usage.
//!
//! When either file comes from a newer version the engine stops accepting
//! usage (see [`Engine::scan_enabled`]) so nothing is credited that could not
//! be remembered.

use std::collections::BTreeMap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pet_core::{
    ActionError, ActionOutcome, Event, LevelProgress, Mood, Need, PetState, Rules, StreakPhase,
    StreakStatus, TokenUsage, advance, apply, feed, play, rest,
};
use pet_sources::{
    ActivityStatus, IdleKind, IdleSource, Observation, ProviderStatus, UsageProvider,
};
use serde_json::Value;

use crate::instance_lock::InstanceLock;
use crate::paths::DataPaths;
use crate::sensors::{SensorConfig, SensorHandle, SensorSink, SensorWorker, SinkClosed};
use crate::startup::{self, Startup, StartupError};
use crate::store::{
    CursorsFile, CursorsStore, LoadSource, PetFile, PetStore, StoreError, WindowPosition,
};
use crate::update::UpdateHandle;

/// Longest allowed gap between two saves of dirty state.
pub const MAX_SAVE_DEBOUNCE: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

/// What the UI asks of the engine.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    /// Spend points to restore hunger.
    Feed,
    /// Spend points to restore happiness.
    Play,
    /// Spend points to restore energy.
    Rest,
    /// The window moved (logical pixels). Non-finite values are ignored.
    SetWindowPosition(WindowPosition),
    /// Write whatever is unsaved (pet and cursors, in the usual order and
    /// step) without waiting for the debounce. Nothing is written when nothing
    /// is dirty, and a state file from a newer version is still never touched.
    SaveNow,
    /// Save and stop the engine thread.
    Shutdown,
}

/// A care action, as recorded in [`Snapshot::last_action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CareAction {
    Feed,
    Play,
    Rest,
}

/// What one provider scan found, plus the cursors to remember with it.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderScan {
    /// The provider's `name()`; also its key in `cursors.json`.
    pub name: &'static str,
    /// Tokens newly seen. All zero on the first scan.
    pub usage: TokenUsage,
    pub status: ProviderStatus,
    pub files_read: usize,
    pub skipped_records: u64,
    /// The provider's exported cursors when they changed. The engine stores
    /// them with the next save, after it has applied `usage`.
    pub cursors: Option<Value>,
}

/// What the sensor thread reports.
#[derive(Debug, Clone, PartialEq)]
pub enum SensorEvent {
    /// One idle reading, already turned into a (possibly empty) sample.
    Activity {
        observation: Observation,
        idle: IdleKind,
    },
    Usage(ProviderScan),
}

/// Everything the engine receives on its channel.
#[derive(Debug)]
pub enum Message {
    Command(Command),
    Sensor(SensorEvent),
}

// ---------------------------------------------------------------------------
// Snapshot
// ---------------------------------------------------------------------------

/// How a provider is doing, as of its latest scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderState {
    pub name: &'static str,
    pub status: ProviderStatus,
    /// Wall-clock time (Unix ms) of the latest scan.
    pub last_scan_ms: i64,
    /// Files opened by the latest scan.
    pub files_read: usize,
    /// Unreadable records skipped since the app started.
    pub skipped_records_total: u64,
}

/// The outcome of the latest care command; `seq` grows with every command so
/// the UI can tell a new result from one it already showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionRecord {
    pub seq: u64,
    pub action: CareAction,
    pub result: Result<ActionOutcome, ActionError>,
}

/// State of the two files, for UI notices.
#[derive(Debug, Clone, PartialEq)]
pub struct StorageStatus {
    /// How `pet.json` was loaded; anything but `Primary`/`Missing` deserves a
    /// notice.
    pub pet_load: LoadSource,
    pub cursors_load: LoadSource,
    /// A file from a newer version is on disk: nothing is saved and usage
    /// scanning is off.
    pub read_only: bool,
    /// The last save failed; the state stays in memory and the save is retried.
    pub last_save_error: Option<String>,
    /// Wall-clock time (Unix ms) of the last successful save.
    pub last_saved_at_ms: Option<i64>,
}

/// An immutable picture of the game for the UI.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    /// Grows with every publication.
    pub revision: u64,
    /// Wall-clock time (Unix ms) the snapshot is current as of.
    pub at_ms: i64,
    /// Needs in whole units, `0..=Rules::need_max`.
    pub hunger: u32,
    pub happiness: u32,
    pub energy: u32,
    pub mood: Mood,
    pub points: u64,
    pub xp: u64,
    pub level: LevelProgress,
    /// The activity streak, its multiplier and break risk.
    pub streak: StreakStatus,
    pub window_position: Option<WindowPosition>,
    /// Latest activity reading; `Unavailable` until the first one.
    pub activity: ActivityStatus,
    /// Which idle mechanism answers; `None` until the first reading.
    pub idle_kind: Option<IdleKind>,
    pub providers: Vec<ProviderState>,
    pub last_action: Option<ActionRecord>,
    pub storage: StorageStatus,
}

/// The latest [`Snapshot`], shared between the engine (writer) and the UI
/// (reader). It keeps only the newest one, so a UI that is not drawing costs
/// no memory.
#[derive(Debug, Clone)]
pub struct SnapshotCell {
    latest: Arc<Mutex<Arc<Snapshot>>>,
}

impl SnapshotCell {
    fn new(initial: Snapshot) -> Self {
        Self {
            latest: Arc::new(Mutex::new(Arc::new(initial))),
        }
    }

    /// The newest snapshot.
    pub fn latest(&self) -> Arc<Snapshot> {
        match self.latest.lock() {
            Ok(guard) => Arc::clone(&guard),
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    fn publish(&self, snapshot: Snapshot) {
        let snapshot = Arc::new(snapshot);
        match self.latest.lock() {
            Ok(mut guard) => *guard = snapshot,
            Err(poisoned) => *poisoned.into_inner() = snapshot,
        }
    }
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

/// Timing knobs of the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineConfig {
    /// How often the engine advances time on its own (decay, snapshot).
    pub tick_interval: Duration,
    /// Dirty state is saved at most this often (clamped to
    /// [`MAX_SAVE_DEBOUNCE`]).
    pub save_debounce: Duration,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            tick_interval: Duration::from_secs(5),
            save_debounce: Duration::from_secs(30),
        }
    }
}

/// Whether the loop keeps going after a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Stop,
}

/// Everything [`Engine::new`] needs, as produced by [`open_engine`].
pub struct EngineParts {
    pub state: PetState,
    pub opened_at_ms: i64,
    pub window_position: Option<WindowPosition>,
    pub pet_store: PetStore,
    pub pet_load: LoadSource,
    pub cursors_store: CursorsStore,
    pub cursors: CursorsFile,
    pub cursors_load: LoadSource,
}

/// The state machine. Pure of threads and clocks: every method takes the
/// current wall-clock time, so tests drive it deterministically.
pub struct Engine {
    rules: Rules,
    state: PetState,
    window_position: Option<WindowPosition>,
    /// The state is current as of this wall-clock time (Unix ms).
    advanced_at_ms: i64,

    pet_store: PetStore,
    cursors_store: CursorsStore,
    cursors: CursorsFile,
    pet_dirty: bool,
    cursors_dirty: bool,
    /// A [`Command::SaveNow`] is waiting for the end of the current message.
    save_requested: bool,
    last_save_attempt_ms: i64,
    save_debounce_ms: i64,
    last_save_error: Option<String>,
    last_saved_at_ms: Option<i64>,
    scan_enabled: Arc<AtomicBool>,

    pet_load: LoadSource,
    cursors_load: LoadSource,
    activity: ActivityStatus,
    idle_kind: Option<IdleKind>,
    providers: BTreeMap<&'static str, ProviderState>,
    last_action: Option<ActionRecord>,
    action_seq: u64,

    snapshots: SnapshotCell,
    revision: u64,
    fault_probe: Option<FaultProbe>,
}

/// Test hook, see [`Engine::set_fault_probe`].
pub type FaultProbe = Box<dyn FnMut(&'static str) + Send>;

impl Engine {
    pub fn new(rules: Rules, parts: EngineParts, config: &EngineConfig) -> Self {
        let read_only = parts.pet_store.is_read_only() || parts.cursors_store.is_read_only();
        let debounce = config.save_debounce.min(MAX_SAVE_DEBOUNCE);
        let mut engine = Self {
            rules,
            state: parts.state,
            window_position: parts.window_position,
            advanced_at_ms: parts.opened_at_ms,
            pet_store: parts.pet_store,
            cursors_store: parts.cursors_store,
            cursors: parts.cursors,
            pet_dirty: false,
            cursors_dirty: false,
            save_requested: false,
            last_save_attempt_ms: parts.opened_at_ms,
            save_debounce_ms: i64::try_from(debounce.as_millis()).unwrap_or(i64::MAX),
            last_save_error: None,
            last_saved_at_ms: None,
            scan_enabled: Arc::new(AtomicBool::new(!read_only)),
            pet_load: parts.pet_load,
            cursors_load: parts.cursors_load,
            activity: ActivityStatus::Unavailable,
            idle_kind: None,
            providers: BTreeMap::new(),
            last_action: None,
            action_seq: 0,
            // Replaced right below; the cell needs a first snapshot.
            snapshots: SnapshotCell::new(placeholder_snapshot()),
            revision: 0,
            fault_probe: None,
        };
        engine.publish(parts.opened_at_ms);
        engine
    }

    /// `true` while usage may be scanned and credited. The flag is shared with
    /// the sensors and turns `false` when a state file turns out to belong to a
    /// newer version.
    pub fn scan_enabled(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.scan_enabled)
    }

    pub fn state(&self) -> &PetState {
        &self.state
    }

    pub fn rules(&self) -> &Rules {
        &self.rules
    }

    /// The cursors as the engine will store them (or has stored them).
    pub fn cursors(&self) -> &CursorsFile {
        &self.cursors
    }

    pub fn snapshots(&self) -> SnapshotCell {
        self.snapshots.clone()
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.snapshots.latest()
    }

    /// Whether anything is waiting to be saved.
    pub fn is_dirty(&self) -> bool {
        self.pet_dirty || self.cursors_dirty
    }

    /// Applies one message, saves if the debounce is due and publishes. No
    /// panic protection; the engine thread uses [`Engine::process`].
    pub fn handle(&mut self, message: Message, now_ms: i64) -> Flow {
        let flow = self.apply_message(message, now_ms);
        self.maybe_save(now_ms);
        self.publish(now_ms);
        flow
    }

    /// Lets time pass without any message: decay, a due save, a fresh
    /// snapshot. No panic protection; see [`Engine::process_tick`].
    pub fn tick(&mut self, now_ms: i64) {
        self.catch_up(now_ms);
        self.maybe_save(now_ms);
        self.publish(now_ms);
    }

    /// [`Engine::handle`] with panic recovery, in two guarded phases.
    ///
    /// 1. *Applying* the message mutates the state, the cursors, the dirty
    ///    flags and the provider table together. If it panics, all of that
    ///    goes back to what it was before the message, so points and cursors
    ///    can never end up out of step. (The scan that carried the message is
    ///    then lost: its provider already moved on. Lost usage is the safe
    ///    direction; crediting it without remembering it, or the reverse, is
    ///    not.)
    /// 2. *Saving and publishing* only read the state. If they panic the state
    ///    is left as it is (rolling back after a successful save would write
    ///    an older pet over newer cursors) and the next message retries.
    pub fn process(&mut self, message: Message, now_ms: i64) -> Flow {
        let checkpoint = self.checkpoint();
        let applied = catch_unwind(AssertUnwindSafe(|| self.apply_message(message, now_ms)));
        let flow = match applied {
            Ok(flow) => flow,
            Err(_) => {
                eprintln!("lokmagame: engine recovered from a panic while applying a message");
                self.restore(checkpoint);
                Flow::Continue
            }
        };
        self.finish(now_ms);
        flow
    }

    /// [`Engine::tick`] with the same two-phase panic recovery as
    /// [`Engine::process`].
    pub fn process_tick(&mut self, now_ms: i64) {
        let checkpoint = self.checkpoint();
        if catch_unwind(AssertUnwindSafe(|| self.catch_up(now_ms))).is_err() {
            eprintln!("lokmagame: engine recovered from a panic while advancing time");
            self.restore(checkpoint);
        }
        self.finish(now_ms);
    }

    /// Test hook: `probe` is called with a label at a few points inside the
    /// engine and may panic to simulate a failure there. Labels:
    /// `"usage_applied"` (usage and cursors applied, nothing saved yet) and
    /// `"publish"` (about to publish a snapshot).
    #[doc(hidden)]
    pub fn set_fault_probe(&mut self, probe: impl FnMut(&'static str) + Send + 'static) {
        self.fault_probe = Some(Box::new(probe));
    }

    fn probe(&mut self, point: &'static str) {
        if let Some(probe) = self.fault_probe.as_mut() {
            probe(point);
        }
    }

    fn apply_message(&mut self, message: Message, now_ms: i64) -> Flow {
        self.catch_up(now_ms);
        let before = self.state.clone();
        let flow = match message {
            Message::Command(command) => self.apply_command(command),
            Message::Sensor(event) => {
                self.apply_sensor(event, now_ms);
                Flow::Continue
            }
        };
        if self.state != before {
            self.pet_dirty = true;
        }
        flow
    }

    /// Save (if due) and publish, each guarded on its own.
    fn finish(&mut self, now_ms: i64) {
        if catch_unwind(AssertUnwindSafe(|| self.maybe_save(now_ms))).is_err() {
            eprintln!("lokmagame: engine recovered from a panic while saving");
        }
        if catch_unwind(AssertUnwindSafe(|| self.publish(now_ms))).is_err() {
            eprintln!("lokmagame: engine recovered from a panic while publishing");
        }
    }

    /// Applies one sensor event and returns the whole points it earned.
    /// `now_ms` stamps the provider's last scan.
    pub fn apply_sensor(&mut self, event: SensorEvent, now_ms: i64) -> u64 {
        match event {
            SensorEvent::Activity { observation, idle } => {
                self.activity = observation.status;
                self.idle_kind = Some(idle);
                match observation.sample {
                    Some(sample) => apply(&mut self.state, &self.rules, &sample),
                    None => 0,
                }
            }
            SensorEvent::Usage(scan) => {
                if !self.scan_enabled.load(Ordering::SeqCst) {
                    return 0;
                }
                let entry = self.providers.entry(scan.name).or_insert(ProviderState {
                    name: scan.name,
                    status: ProviderStatus::Ok,
                    last_scan_ms: now_ms,
                    files_read: 0,
                    skipped_records_total: 0,
                });
                entry.status = scan.status;
                entry.last_scan_ms = now_ms;
                entry.files_read = scan.files_read;
                entry.skipped_records_total = entry
                    .skipped_records_total
                    .saturating_add(scan.skipped_records);

                let earned = apply(&mut self.state, &self.rules, &Event::TokenUsage(scan.usage));
                if let Some(cursors) = scan.cursors {
                    self.cursors.providers.insert(scan.name.to_owned(), cursors);
                    self.cursors_dirty = true;
                    // The pet goes to disk in the same step as its cursors.
                    self.pet_dirty = true;
                }
                self.probe("usage_applied");
                earned
            }
        }
    }

    /// Saves now if anything is dirty (or `force`, for the pet file), ignoring
    /// the debounce. Used on exit.
    pub fn save_now(&mut self, now_ms: i64, force: bool) {
        self.catch_up(now_ms);
        if force || self.is_dirty() {
            self.save(now_ms, force);
        }
        self.publish(now_ms);
    }

    /// Everything applying a message can change, for [`Engine::restore`].
    pub fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            state: self.state.clone(),
            advanced_at_ms: self.advanced_at_ms,
            window_position: self.window_position,
            cursors: self.cursors.clone(),
            pet_dirty: self.pet_dirty,
            cursors_dirty: self.cursors_dirty,
            activity: self.activity,
            idle_kind: self.idle_kind,
            providers: self.providers.clone(),
            last_action: self.last_action,
            action_seq: self.action_seq,
        }
    }

    /// Goes back to a [`Checkpoint`] after a panic while applying a message.
    pub fn restore(&mut self, checkpoint: Checkpoint) {
        self.state = checkpoint.state;
        self.advanced_at_ms = checkpoint.advanced_at_ms;
        self.window_position = checkpoint.window_position;
        self.cursors = checkpoint.cursors;
        self.pet_dirty = checkpoint.pet_dirty;
        self.cursors_dirty = checkpoint.cursors_dirty;
        self.activity = checkpoint.activity;
        self.idle_kind = checkpoint.idle_kind;
        self.providers = checkpoint.providers;
        self.last_action = checkpoint.last_action;
        self.action_seq = checkpoint.action_seq;
    }

    /// Advances the state to `now_ms`. A clock that moved backwards only
    /// re-anchors: no decay, no points.
    fn catch_up(&mut self, now_ms: i64) {
        let elapsed = now_ms.saturating_sub(self.advanced_at_ms);
        if elapsed > 0 {
            advance(&mut self.state, &self.rules, elapsed);
        }
        self.advanced_at_ms = now_ms;
    }

    fn apply_command(&mut self, command: Command) -> Flow {
        let (action, result) = match command {
            Command::Shutdown => return Flow::Stop,
            Command::SaveNow => {
                // Saved by `maybe_save` once the whole message is applied.
                self.save_requested = true;
                return Flow::Continue;
            }
            Command::SetWindowPosition(position) => {
                if position.x.is_finite()
                    && position.y.is_finite()
                    && self.window_position != Some(position)
                {
                    self.window_position = Some(position);
                    self.pet_dirty = true;
                }
                return Flow::Continue;
            }
            Command::Feed => (CareAction::Feed, feed(&mut self.state, &self.rules)),
            Command::Play => (CareAction::Play, play(&mut self.state, &self.rules)),
            Command::Rest => (CareAction::Rest, rest(&mut self.state, &self.rules)),
        };
        self.action_seq += 1;
        self.last_action = Some(ActionRecord {
            seq: self.action_seq,
            action,
            result,
        });
        Flow::Continue
    }

    fn maybe_save(&mut self, now_ms: i64) {
        let requested = std::mem::take(&mut self.save_requested);
        if !self.is_dirty() {
            return;
        }
        let since = now_ms.saturating_sub(self.last_save_attempt_ms);
        // `since < 0`: the clock went backwards; do not wait for it to catch up.
        if requested || since >= self.save_debounce_ms || since < 0 {
            self.save(now_ms, false);
        }
    }

    /// One save attempt: the pet, then (only if the pet made it) the cursors.
    fn save(&mut self, now_ms: i64, force_pet: bool) {
        self.last_save_attempt_ms = now_ms;
        if self.pet_store.is_read_only() {
            // A newer version owns the file; nothing may be written.
            self.pet_dirty = false;
            self.cursors_dirty = false;
            return;
        }
        let mut failure = None;

        if self.pet_dirty || force_pet {
            let file = PetFile::new(&self.state, now_ms, self.window_position);
            match self.pet_store.save(&file) {
                Ok(()) => self.pet_dirty = false,
                Err(err) => failure = Some(self.note_save_error(err)),
            }
        }
        if failure.is_none() && self.cursors_dirty {
            match self.cursors_store.save(&self.cursors) {
                Ok(()) => self.cursors_dirty = false,
                Err(err) => failure = Some(self.note_save_error(err)),
            }
        }

        match failure {
            None => {
                self.last_save_error = None;
                self.last_saved_at_ms = Some(now_ms);
            }
            Some(message) => {
                eprintln!("lokmagame: save failed, will retry: {message}");
                self.last_save_error = Some(message);
            }
        }
    }

    fn note_save_error(&self, err: StoreError) -> String {
        if matches!(err, StoreError::ReadOnly) {
            // A newer-version file appeared; stop crediting usage.
            self.scan_enabled.store(false, Ordering::SeqCst);
        }
        err.to_string()
    }

    fn publish(&mut self, now_ms: i64) {
        self.probe("publish");
        self.revision += 1;
        let snapshot = Snapshot {
            revision: self.revision,
            at_ms: now_ms,
            hunger: self.state.need(Need::Hunger),
            happiness: self.state.need(Need::Happiness),
            energy: self.state.need(Need::Energy),
            mood: self.state.mood(),
            points: self.state.points,
            xp: self.state.xp,
            level: self.state.level_progress(&self.rules),
            streak: self.state.streak_status(&self.rules),
            window_position: self.window_position,
            activity: self.activity,
            idle_kind: self.idle_kind,
            providers: self.providers.values().cloned().collect(),
            last_action: self.last_action,
            storage: StorageStatus {
                pet_load: self.pet_load.clone(),
                cursors_load: self.cursors_load.clone(),
                read_only: self.pet_store.is_read_only()
                    || self.cursors_store.is_read_only()
                    || !self.scan_enabled.load(Ordering::SeqCst),
                last_save_error: self.last_save_error.clone(),
                last_saved_at_ms: self.last_saved_at_ms,
            },
        };
        self.snapshots.publish(snapshot);
    }
}

/// State saved before a message so a panic can be undone.
#[derive(Debug, Clone)]
pub struct Checkpoint {
    state: PetState,
    advanced_at_ms: i64,
    window_position: Option<WindowPosition>,
    cursors: CursorsFile,
    pet_dirty: bool,
    cursors_dirty: bool,
    activity: ActivityStatus,
    idle_kind: Option<IdleKind>,
    providers: BTreeMap<&'static str, ProviderState>,
    last_action: Option<ActionRecord>,
    action_seq: u64,
}

fn placeholder_snapshot() -> Snapshot {
    Snapshot {
        revision: 0,
        at_ms: 0,
        hunger: 0,
        happiness: 0,
        energy: 0,
        mood: Mood::Sad,
        points: 0,
        xp: 0,
        level: LevelProgress {
            level: 1,
            xp_into_level: 0,
            xp_for_next_level: 0,
        },
        streak: StreakStatus {
            streak_ms: 0,
            bonus_percent: 0,
            next_tier_ms: None,
            phase: StreakPhase::Steady,
        },
        window_position: None,
        activity: ActivityStatus::Unavailable,
        idle_kind: None,
        providers: Vec::new(),
        last_action: None,
        storage: StorageStatus {
            pet_load: LoadSource::Missing,
            cursors_load: LoadSource::Missing,
            read_only: false,
            last_save_error: None,
            last_saved_at_ms: None,
        },
    }
}

/// Stable lowercase label of a [`LoadSource`], for diagnostics.
pub fn load_label(source: &LoadSource) -> &'static str {
    match source {
        LoadSource::Primary => "primary",
        LoadSource::Missing => "missing",
        LoadSource::Migrated { .. } => "migrated",
        LoadSource::Backup { .. } => "backup",
        LoadSource::Reset { .. } => "reset",
        LoadSource::FutureVersion { .. } => "future_version",
    }
}

// ---------------------------------------------------------------------------
// Opening
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum OpenError {
    Startup(StartupError),
    Cursors(StoreError),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Startup(err) => write!(f, "{err}"),
            Self::Cursors(err) => write!(f, "cannot load cursors.json: {err}"),
        }
    }
}

impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Startup(err) => Some(err),
            Self::Cursors(err) => Some(err),
        }
    }
}

/// The engine, plus the instance lock that must outlive it.
pub struct Opened {
    pub engine: Engine,
    pub lock: InstanceLock,
    /// How `pet.json` was loaded, with the offline catch-up that was applied.
    pub startup: startup::StartupReport,
}

/// Runs the startup sequence (lock, `pet.json`, offline catch-up), loads
/// `cursors.json` and builds the engine. Writes nothing.
pub fn open_engine(
    paths: &DataPaths,
    rules: Rules,
    config: &EngineConfig,
    now_ms: i64,
) -> Result<Opened, OpenError> {
    let Startup {
        state,
        window_position,
        opened_at_ms,
        store,
        lock,
        report,
    } = startup::open(paths, &rules, now_ms).map_err(OpenError::Startup)?;

    let mut cursors_store = CursorsStore::new(paths.cursors_file());
    let loaded = cursors_store
        .load(now_ms, CursorsFile::new)
        .map_err(OpenError::Cursors)?;

    let parts = EngineParts {
        state,
        opened_at_ms,
        window_position,
        pet_store: store,
        pet_load: report.load.clone(),
        cursors_store,
        cursors: loaded.document,
        cursors_load: loaded.source,
    };
    Ok(Opened {
        engine: Engine::new(rules, parts, config),
        lock,
        startup: report,
    })
}

// ---------------------------------------------------------------------------
// The thread
// ---------------------------------------------------------------------------

/// The engine thread has stopped; nothing is listening any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineStopped;

impl fmt::Display for EngineStopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the engine has stopped")
    }
}

impl std::error::Error for EngineStopped {}

/// Lets sensors hand events to the engine thread.
#[derive(Debug, Clone)]
pub struct EngineSink {
    tx: Sender<Message>,
}

impl SensorSink for EngineSink {
    fn send(&self, event: SensorEvent) -> Result<(), SinkClosed> {
        self.tx.send(Message::Sensor(event)).map_err(|_| SinkClosed)
    }
}

/// The UI's side of a running engine.
pub struct EngineHandle {
    tx: Sender<Message>,
    snapshots: SnapshotCell,
    thread: Option<JoinHandle<()>>,
}

impl EngineHandle {
    /// Queues a command. The result of a care command shows up in
    /// [`Snapshot::last_action`].
    pub fn send(&self, command: Command) -> Result<(), EngineStopped> {
        self.tx
            .send(Message::Command(command))
            .map_err(|_| EngineStopped)
    }

    /// A sink for the sensor thread.
    pub fn sink(&self) -> EngineSink {
        EngineSink {
            tx: self.tx.clone(),
        }
    }

    /// The newest snapshot.
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.snapshots.latest()
    }

    pub fn snapshots(&self) -> SnapshotCell {
        self.snapshots.clone()
    }

    /// Saves and stops the engine thread, then waits for it.
    pub fn shutdown(mut self) -> thread::Result<()> {
        self.stop()
    }

    fn stop(&mut self) -> thread::Result<()> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        // Ignore a send error: the thread is already gone.
        let _ = self.tx.send(Message::Command(Command::Shutdown));
        thread.join()
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Moves `engine` onto its own thread. `clock` supplies wall-clock Unix
/// milliseconds ([`startup::unix_now_ms`] in production).
///
/// A panic while handling one message is caught (see [`Engine::process`]) and
/// the loop continues, so one bad message never takes the game down.
pub fn spawn_engine(
    mut engine: Engine,
    tick_interval: Duration,
    mut clock: impl FnMut() -> i64 + Send + 'static,
) -> EngineHandle {
    let (tx, rx) = mpsc::channel::<Message>();
    let snapshots = engine.snapshots();
    let tick_interval = tick_interval.max(Duration::from_millis(1));

    let thread = thread::Builder::new()
        .name("engine".into())
        .spawn(move || {
            let mut next_tick = Instant::now() + tick_interval;
            loop {
                let wait = next_tick.saturating_duration_since(Instant::now());
                let received = rx.recv_timeout(wait);
                let mut stop = false;
                match received {
                    Ok(message) => match catch_unwind(AssertUnwindSafe(&mut clock)) {
                        Ok(now) => {
                            if engine.process(message, now) == Flow::Stop {
                                stop = true;
                            }
                        }
                        // The clock itself failed: the message is dropped.
                        Err(_) => eprintln!("lokmagame: engine dropped a message (clock panic)"),
                    },
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => stop = true,
                }
                if stop {
                    break;
                }
                if Instant::now() >= next_tick {
                    next_tick = Instant::now() + tick_interval;
                    match catch_unwind(AssertUnwindSafe(&mut clock)) {
                        Ok(now) => engine.process_tick(now),
                        Err(_) => eprintln!("lokmagame: engine skipped a tick (clock panic)"),
                    }
                }
            }
            // Final save. A panic here must not hide the thread's exit.
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let now = clock();
                engine.save_now(now, true);
            }));
        })
        .expect("the OS refused to start the engine thread");

    EngineHandle {
        tx,
        snapshots,
        thread: Some(thread),
    }
}

// ---------------------------------------------------------------------------
// Everything together
// ---------------------------------------------------------------------------

/// Timing of the whole runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RuntimeConfig {
    pub engine: EngineConfig,
    pub sensors: SensorConfig,
}

/// A running engine with its sensor thread. Dropping it stops the updater (if
/// any) and the sensors first and then the engine (which saves); the instance
/// lock is released last. [`Runtime::shutdown`] is the same, spelled out.
pub struct Runtime {
    // Field order is drop order: updater, sensors, then engine, then the lock.
    updater: Option<UpdateHandle>,
    sensors: SensorHandle,
    engine: EngineHandle,
    _lock: InstanceLock,
    startup: startup::StartupReport,
}

impl Runtime {
    /// Opens the state files, spawns the engine and the sensor thread. The
    /// sensors restore their cursors from `cursors.json` first and, when a
    /// state file is read-only, never scan.
    pub fn start(
        paths: &DataPaths,
        rules: Rules,
        idle: Box<dyn IdleSource>,
        providers: Vec<Box<dyn UsageProvider>>,
        config: RuntimeConfig,
    ) -> Result<Self, OpenError> {
        let opened = open_engine(paths, rules.clone(), &config.engine, startup::unix_now_ms())?;
        let Opened {
            engine,
            lock,
            startup,
        } = opened;

        let mut worker = SensorWorker::new(idle, &rules, providers, engine.scan_enabled());
        worker.restore_cursors(engine.cursors());

        let handle = spawn_engine(engine, config.engine.tick_interval, startup::unix_now_ms);
        let sensors = worker.spawn(handle.sink(), config.sensors);
        Ok(Self {
            updater: None,
            sensors,
            engine: handle,
            _lock: lock,
            startup,
        })
    }

    pub fn engine(&self) -> &EngineHandle {
        &self.engine
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.engine.snapshot()
    }

    /// How the app opened (state load source, offline catch-up).
    pub fn startup_report(&self) -> &startup::StartupReport {
        &self.startup
    }

    /// Hands the update worker to the runtime (window mode only), so it
    /// stops before the sensors and the engine when the runtime goes.
    pub fn attach_updater(&mut self, updater: UpdateHandle) {
        self.updater = Some(updater);
    }

    /// The update worker, when the window mode started one.
    pub fn updater(&self) -> Option<&UpdateHandle> {
        self.updater.as_ref()
    }

    /// Stops the updater and the sensors, then saves and stops the engine. The
    /// instance lock is released when this returns.
    pub fn shutdown(self) {
        let Self {
            updater,
            sensors,
            engine,
            ..
        } = self;
        drop(updater);
        drop(sensors);
        let _ = engine.shutdown();
    }
}
