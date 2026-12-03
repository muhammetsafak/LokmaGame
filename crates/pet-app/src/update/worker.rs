//! The "updater" thread: schedules the update check, downloads and installs on
//! request, and keeps the state the UI shows (ADR-015).
//!
//! The UI never blocks on the network. It owns an [`UpdateHandle`]: it reads
//! [`UpdateHandle::state`] each frame and sends requests ([`check_now`],
//! [`install`], [`set_enabled`]); the worker thread does the work and calls the
//! repaint hook ([`set_repaint_hook`]) after every state change, the same shape
//! as the tray channel (`ui/tray.rs`) and the sensor loop (`sensors.rs`:
//! `recv_timeout` on a stop channel).
//!
//! Nothing here touches the engine: no new `Command`, `SensorEvent` or
//! `Snapshot` field. The updater has its own state cell.
//!
//! Nothing is installed without a request: a found update only becomes
//! [`UpdateState::Available`]; the download starts when the UI calls
//! [`UpdateHandle::install`].
//!
//! [`check_now`]: UpdateHandle::check_now
//! [`install`]: UpdateHandle::install
//! [`set_enabled`]: UpdateHandle::set_enabled
//! [`set_repaint_hook`]: UpdateHandle::set_repaint_hook

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use super::check::{self, CheckError, CheckOutcome, Release};
use super::install::{self, InstallError, InstallTarget, Relaunch, SwapStrategy};
use super::manifest;
use super::transport::{BaseUrl, HttpsTransport, Transport};
use super::verify::PublicKey;

/// The first check happens this long after start-up (ADR-015).
pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(30);
/// Checks repeat this often (ADR-015).
pub const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// How long dropping the handle waits for a request that is in flight.
const STOP_GRACE: Duration = Duration::from_secs(1);

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// Why the last check or installation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateFailure {
    /// A short stable code (`not_writable`, `hash_mismatch`, `download_failed`,
    /// ...; see `CheckError::code` and `InstallError::code`).
    pub code: &'static str,
    pub message: String,
}

impl UpdateFailure {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The program's folder cannot be written to, so an update can only be
    /// installed by hand.
    pub fn is_not_writable(&self) -> bool {
        self.code == "not_writable"
    }
}

impl From<&CheckError> for UpdateFailure {
    fn from(err: &CheckError) -> Self {
        Self::new(err.code(), err.to_string())
    }
}

impl From<&InstallError> for UpdateFailure {
    fn from(err: &InstallError) -> Self {
        Self::new(err.code(), err.to_string())
    }
}

/// What the updater is doing, as far as the UI cares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateState {
    /// The user turned update checks off (or the setting is unknown). No
    /// request is made.
    Disabled,
    /// Waiting for the next scheduled check.
    Idle,
    Checking,
    UpToDate,
    /// A newer, verified release exists; nothing is downloaded yet.
    Available {
        version: String,
    },
    /// The archive is being downloaded, verified and installed.
    Downloading,
    /// The new version is in place; restart to use it (see
    /// [`install::hand_over`]).
    ReadyToRestart,
    Failed {
        reason: UpdateFailure,
    },
}

// ---------------------------------------------------------------------------
// Backend: what the worker asks for
// ---------------------------------------------------------------------------

/// Lets the worker hold off the point of no return while the app is closing.
/// The backend runs the swap inside [`CommitGuard::run`]; if the app is already
/// shutting down the swap is not started (`None`), and dropping the handle
/// waits for a swap that is under way, so the process is never killed between
/// the two renames.
pub struct CommitGuard<'a> {
    shared: &'a Shared,
}

impl CommitGuard<'_> {
    pub fn run<T>(&self, commit: impl FnOnce() -> T) -> Option<T> {
        let _held = lock(&self.shared.commit);
        if self.shared.stopping.load(Ordering::SeqCst) {
            None
        } else {
            Some(commit())
        }
    }
}

/// The work behind the worker. The real one is [`ReleaseBackend`]; tests use a
/// scripted one.
pub trait UpdateBackend: Send {
    /// One update check.
    fn check(&mut self) -> Result<CheckOutcome, CheckError>;

    /// Downloads, verifies and installs `release`.
    fn install(&mut self, release: &Release, guard: &CommitGuard<'_>) -> Result<(), InstallError>;

    /// How to start the new program after a successful [`install`].
    ///
    /// [`install`]: UpdateBackend::install
    fn relaunch(&self) -> Option<Relaunch> {
        None
    }
}

/// Checks against the release page and installs over the running program.
pub struct ReleaseBackend {
    transport: Box<dyn Transport + Send>,
    base: BaseUrl,
    keys: Vec<PublicKey>,
    current_version: String,
    platform: String,
    target: InstallTarget,
    strategy: SwapStrategy,
}

impl ReleaseBackend {
    /// The real setup: embedded keys, `LOKMAGAME_UPDATE_URL` or the default URL,
    /// this build's platform, the running executable.
    pub fn system() -> Result<Self, UpdateFailure> {
        let keys = super::embedded_keys()
            .map_err(|err| UpdateFailure::new("embedded_key_invalid", err.to_string()))?;
        let base = super::base_url_from(std::env::var_os(super::ENV_UPDATE_URL))
            .map_err(|err| UpdateFailure::new("bad_update_url", err.to_string()))?;
        let platform = manifest::current_platform().ok_or_else(|| {
            UpdateFailure::new(
                "unsupported_platform",
                "no release archive exists for this platform",
            )
        })?;
        // Worked out now, before any swap (see the `install` module docs).
        let target =
            InstallTarget::for_running_executable().map_err(|err| UpdateFailure::from(&err))?;
        Ok(Self::new(
            Box::new(HttpsTransport::for_base(&base)),
            base,
            keys,
            env!("CARGO_PKG_VERSION"),
            platform,
            target,
            SwapStrategy::native(),
        ))
    }

    pub fn new(
        transport: Box<dyn Transport + Send>,
        base: BaseUrl,
        keys: Vec<PublicKey>,
        current_version: &str,
        platform: &str,
        target: InstallTarget,
        strategy: SwapStrategy,
    ) -> Self {
        Self {
            transport,
            base,
            keys,
            current_version: current_version.to_owned(),
            platform: platform.to_owned(),
            target,
            strategy,
        }
    }
}

impl UpdateBackend for ReleaseBackend {
    fn check(&mut self) -> Result<CheckOutcome, CheckError> {
        check::check(
            self.transport.as_ref(),
            &self.base,
            &self.keys,
            &self.current_version,
            &self.platform,
        )
    }

    fn install(&mut self, release: &Release, guard: &CommitGuard<'_>) -> Result<(), InstallError> {
        let staged = install::stage(
            self.transport.as_ref(),
            release,
            &self.platform,
            &self.target,
        )?;
        guard
            .run(|| staged.commit(self.strategy))
            .unwrap_or(Err(InstallError::Cancelled))
    }

    fn relaunch(&self) -> Option<Relaunch> {
        Some(Relaunch::for_target(&self.target))
    }
}

// ---------------------------------------------------------------------------
// Handle
// ---------------------------------------------------------------------------

/// Timing and the initial setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerConfig {
    /// The user's choice. `false` means no request until [`UpdateHandle::set_enabled`].
    pub enabled: bool,
    pub first_delay: Duration,
    pub interval: Duration,
}

impl WorkerConfig {
    /// ADR-015 timing: first check after 30 s, then every 24 h.
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            first_delay: FIRST_CHECK_DELAY,
            interval: CHECK_INTERVAL,
        }
    }
}

type RepaintHook = Arc<dyn Fn() + Send + Sync>;

struct Shared {
    state: Mutex<UpdateState>,
    repaint: Mutex<Option<RepaintHook>>,
    relaunch: Option<Relaunch>,
    /// Set when the handle is dropped.
    stopping: AtomicBool,
    /// Held while a swap runs (see [`CommitGuard`]).
    commit: Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    fn set_state(&self, state: UpdateState) {
        {
            let mut current = lock(&self.state);
            if *current == state {
                return;
            }
            *current = state;
        }
        let hook = lock(&self.repaint).clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    fn state(&self) -> UpdateState {
        lock(&self.state).clone()
    }
}

enum Request {
    SetEnabled(bool),
    CheckNow,
    Install,
    Stop,
}

/// The UI's side of the updater. Dropping it stops the thread: a swap that is
/// under way is waited for, a request on the network for up to a second, then
/// the thread is left to die with the process.
pub struct UpdateHandle {
    shared: Arc<Shared>,
    requests: Sender<Request>,
    done: mpsc::Receiver<()>,
}

/// Starts the updater thread.
pub fn spawn(config: WorkerConfig, backend: Box<dyn UpdateBackend>) -> UpdateHandle {
    let initial = if config.enabled {
        UpdateState::Idle
    } else {
        UpdateState::Disabled
    };
    let shared = Arc::new(Shared {
        state: Mutex::new(initial),
        repaint: Mutex::new(None),
        relaunch: backend.relaunch(),
        stopping: AtomicBool::new(false),
        commit: Mutex::new(()),
    });
    let (requests, inbox) = mpsc::channel();
    let (done_tx, done) = mpsc::channel();
    let worker = Worker {
        shared: Arc::clone(&shared),
        inbox,
        backend,
        config,
        enabled: config.enabled,
        release: None,
    };
    thread::Builder::new()
        .name("updater".into())
        .spawn(move || {
            worker.run();
            let _ = done_tx.send(());
        })
        .expect("the OS refused to start the updater thread");
    UpdateHandle {
        shared,
        requests,
        done,
    }
}

impl UpdateHandle {
    pub fn state(&self) -> UpdateState {
        self.shared.state()
    }

    /// Turns background checks on or off (the menu setting). Turning them on
    /// schedules a check after the first-check delay; off cancels it and the
    /// state becomes [`UpdateState::Disabled`].
    pub fn set_enabled(&self, enabled: bool) {
        let _ = self.requests.send(Request::SetEnabled(enabled));
    }

    /// Checks now. Ignored while checks are off or an update is being
    /// installed.
    pub fn check_now(&self) {
        let _ = self.requests.send(Request::CheckNow);
    }

    /// Downloads and installs the release that made the state `Available`.
    /// Ignored in any other state (a failed installation may be retried).
    pub fn install(&self) {
        let _ = self.requests.send(Request::Install);
    }

    /// What to start once the state is [`UpdateState::ReadyToRestart`]; pass it
    /// to [`install::hand_over`] after the runtime was shut down.
    pub fn relaunch_plan(&self) -> Option<Relaunch> {
        self.shared.relaunch.clone()
    }

    /// Called from the worker thread after every state change; the UI passes
    /// `ctx.request_repaint()` here. Replaces an earlier hook.
    pub fn set_repaint_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        *lock(&self.shared.repaint) = Some(Arc::new(hook));
    }
}

impl Drop for UpdateHandle {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        let _ = self.requests.send(Request::Stop);
        // A swap in progress finishes; a new one will not start.
        drop(lock(&self.shared.commit));
        // An idle worker answers at once; one waiting on the network is left
        // behind (the process is about to end).
        let _ = self.done.recv_timeout(STOP_GRACE);
    }
}

// ---------------------------------------------------------------------------
// The worker thread
// ---------------------------------------------------------------------------

struct Worker {
    shared: Arc<Shared>,
    inbox: mpsc::Receiver<Request>,
    backend: Box<dyn UpdateBackend>,
    config: WorkerConfig,
    enabled: bool,
    /// The release behind `Available` (kept for a retry after a failed
    /// installation).
    release: Option<Release>,
}

impl Worker {
    fn run(mut self) {
        let mut next_check = self
            .enabled
            .then(|| Instant::now() + self.config.first_delay);
        loop {
            let request = match next_check {
                Some(at) => self
                    .inbox
                    .recv_timeout(at.saturating_duration_since(Instant::now())),
                None => self
                    .inbox
                    .recv()
                    .map_err(|_| RecvTimeoutError::Disconnected),
            };
            match request {
                Err(RecvTimeoutError::Timeout) => {
                    next_check = Some(Instant::now() + self.config.interval);
                    // An update that is already known is not looked for again.
                    if self.enabled && !self.update_is_known() {
                        self.check();
                    }
                }
                Err(RecvTimeoutError::Disconnected) | Ok(Request::Stop) => return,
                Ok(Request::SetEnabled(true)) => {
                    if !self.enabled {
                        self.enabled = true;
                        if self.shared.state() == UpdateState::Disabled {
                            self.shared.set_state(UpdateState::Idle);
                        }
                        next_check = Some(Instant::now() + self.config.first_delay);
                    }
                }
                Ok(Request::SetEnabled(false)) => {
                    self.enabled = false;
                    next_check = None;
                    // A finished installation is not taken back.
                    if self.shared.state() != UpdateState::ReadyToRestart {
                        self.release = None;
                        self.shared.set_state(UpdateState::Disabled);
                    }
                }
                Ok(Request::CheckNow) => {
                    if self.enabled && self.shared.state() != UpdateState::ReadyToRestart {
                        next_check = Some(Instant::now() + self.config.interval);
                        self.check();
                    }
                }
                Ok(Request::Install) => {
                    if self.enabled {
                        self.install();
                    }
                }
            }
            if self.shared.state() == UpdateState::ReadyToRestart {
                next_check = None;
            }
        }
    }

    fn update_is_known(&self) -> bool {
        matches!(self.shared.state(), UpdateState::Available { .. })
    }

    fn check(&mut self) {
        self.shared.set_state(UpdateState::Checking);
        let outcome = catch_unwind(AssertUnwindSafe(|| self.backend.check()));
        let state = match outcome {
            Ok(Ok(CheckOutcome::Available(release))) => {
                let version = release.version.to_string();
                self.release = Some(release);
                UpdateState::Available { version }
            }
            // Never offered: no downgrades (ADR-015).
            Ok(Ok(CheckOutcome::UpToDate { .. } | CheckOutcome::OlderThanCurrent { .. })) => {
                self.release = None;
                UpdateState::UpToDate
            }
            Ok(Err(err)) => {
                self.release = None;
                UpdateState::Failed {
                    reason: UpdateFailure::from(&err),
                }
            }
            Err(_) => {
                self.release = None;
                UpdateState::Failed {
                    reason: UpdateFailure::new("internal_error", "the update check panicked"),
                }
            }
        };
        self.shared.set_state(state);
    }

    fn install(&mut self) {
        let state = self.shared.state();
        let may_install = matches!(
            state,
            UpdateState::Available { .. } | UpdateState::Failed { .. }
        );
        let Some(release) = self.release.clone().filter(|_| may_install) else {
            return;
        };
        self.shared.set_state(UpdateState::Downloading);
        let guard = CommitGuard {
            shared: &self.shared,
        };
        let backend = &mut self.backend;
        let outcome = catch_unwind(AssertUnwindSafe(|| backend.install(&release, &guard)));
        let state = match outcome {
            Ok(Ok(())) => UpdateState::ReadyToRestart,
            Ok(Err(err)) => {
                if matches!(err, InstallError::Download(_)) {
                    // The release page moved on (a newer release makes the
                    // `latest/download/<old archive>` URL a 404) or the
                    // network is down. Retrying the stale release cannot
                    // help: forget it and look again, so the state shows
                    // what is really there (the newer release, up to date, or
                    // the check's own failure).
                    self.release = None;
                    self.shared.set_state(UpdateState::Failed {
                        reason: UpdateFailure::from(&err),
                    });
                    self.check();
                    return;
                }
                UpdateState::Failed {
                    reason: UpdateFailure::from(&err),
                }
            }
            Err(_) => UpdateState::Failed {
                reason: UpdateFailure::new("internal_error", "the installation panicked"),
            },
        };
        self.shared.set_state(state);
    }
}
