//! The sensor thread: polls the OS idle time and scans the usage providers,
//! and hands what it finds to the engine.
//!
//! The sensors never touch the pet. They also never write `cursors.json`: a
//! provider's cursors travel inside the [`SensorEvent`] that reports its usage,
//! so the engine stores them only after it has applied that usage (see the
//! engine module). If the engine is gone the send fails, the worker stops, and
//! nothing about that scan reaches disk.
//!
//! Everything here runs off the UI thread: an open Win32 tray menu freezes the
//! UI loop, and a provider scan can touch many files.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pet_core::{Rules, TokenUsage};
use pet_sources::{ActivityMeter, IdleSource, ProviderStatus, UsageProvider};
use serde_json::Value;

use crate::engine::{ProviderScan, SensorEvent};
use crate::store::CursorsFile;

/// The receiving end of the sensors is gone (the engine stopped).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SinkClosed;

/// Where sensor events go.
pub trait SensorSink {
    fn send(&self, event: SensorEvent) -> Result<(), SinkClosed>;
}

/// How often the sensor thread polls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// Idle polling. Keep it at or below `Rules::max_activity_sample_ms`,
    /// otherwise the core truncates each span and active time is lost.
    pub idle_interval: Duration,
    /// Usage scans.
    pub scan_interval: Duration,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            idle_interval: Duration::from_secs(5),
            scan_interval: Duration::from_secs(45),
        }
    }
}

/// The idle source, the activity meter and the providers, ready to be polled.
pub struct SensorWorker {
    idle: Box<dyn IdleSource>,
    meter: ActivityMeter,
    providers: Vec<ProviderSlot>,
    scan_enabled: Arc<AtomicBool>,
}

/// A provider plus what is needed to rebuild it after a panic.
struct ProviderSlot {
    provider: Box<dyn UsageProvider>,
    /// The cursors the engine last accepted for this provider (or that were
    /// restored from `cursors.json` at start). `None` while the provider has
    /// never reported cursors.
    accepted: Option<Value>,
    /// Set when the provider panicked and could not be rebuilt; it is not
    /// scanned again in this session.
    disabled: bool,
}

impl SensorWorker {
    /// `scan_enabled` is the engine's flag ([`Engine::scan_enabled`]): while it
    /// is `false` providers are not scanned.
    ///
    /// [`Engine::scan_enabled`]: crate::engine::Engine::scan_enabled
    pub fn new(
        idle: Box<dyn IdleSource>,
        rules: &Rules,
        providers: Vec<Box<dyn UsageProvider>>,
        scan_enabled: Arc<AtomicBool>,
    ) -> Self {
        Self {
            idle,
            meter: ActivityMeter::new(Duration::from_millis(rules.idle_threshold_ms)),
            providers: providers
                .into_iter()
                .map(|provider| ProviderSlot {
                    provider,
                    accepted: None,
                    disabled: false,
                })
                .collect(),
            scan_enabled,
        }
    }

    /// Hands each provider the cursors stored for it. A provider without an
    /// entry (or with an unusable one) keeps its fresh state, so its next scan
    /// is a first scan: existing records are not credited. Does nothing while
    /// scanning is disabled.
    pub fn restore_cursors(&mut self, cursors: &CursorsFile) {
        if !self.scan_enabled.load(Ordering::SeqCst) {
            return;
        }
        for slot in &mut self.providers {
            let name = slot.provider.name();
            if let Some(state) = cursors.providers.get(name) {
                match slot.provider.restore_cursors(state) {
                    Ok(()) => slot.accepted = Some(state.clone()),
                    Err(err) => {
                        eprintln!("lokmagame: ignoring the stored cursors of {name}: {err}");
                    }
                }
            }
        }
    }

    /// Reads the idle time once. `now_ms` is monotonic milliseconds from any
    /// fixed origin; consecutive readings are measured against each other.
    ///
    /// While the session is locked no idle reading is taken and the meter is
    /// paused: no sample reaches the core, and the first reading after the
    /// unlock only re-anchors, so the streak neither grows nor breaks
    /// (ADR-016). A source that cannot tell (`None`) counts as unlocked.
    pub fn poll_idle(&mut self, now_ms: i64, sink: &dyn SensorSink) -> Result<(), SinkClosed> {
        let observation = if self.idle.session_locked() == Some(true) {
            self.meter.pause()
        } else {
            let reading = self.idle.idle_for();
            self.meter.observe(now_ms, reading)
        };
        sink.send(SensorEvent::Activity {
            observation,
            idle: self.idle.kind(),
        })
    }

    /// Scans every provider and sends one [`SensorEvent::Usage`] per provider.
    /// Stops at the first closed sink. Sends nothing while scanning is
    /// disabled.
    pub fn scan_providers(&mut self, sink: &dyn SensorSink) -> Result<(), SinkClosed> {
        if !self.scan_enabled.load(Ordering::SeqCst) {
            return Ok(());
        }
        for slot in &mut self.providers {
            let name = slot.provider.name();
            if slot.disabled {
                sink.send(SensorEvent::Usage(degraded(
                    name,
                    "the provider panicked and is off for this session",
                )))?;
                continue;
            }
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let report = slot.provider.scan();
                let cursors = report
                    .cursors_changed
                    .then(|| slot.provider.export_cursors());
                (report, cursors)
            }));
            match outcome {
                Ok((report, cursors)) => {
                    let scan = ProviderScan {
                        name,
                        usage: report.usage,
                        status: report.status,
                        files_read: report.files_read,
                        skipped_records: report.skipped_records,
                        cursors: cursors.clone(),
                    };
                    sink.send(SensorEvent::Usage(scan))?;
                    // Remember what the engine now holds.
                    if cursors.is_some() {
                        slot.accepted = cursors;
                    }
                }
                Err(_) => {
                    // The provider changes its cursor book in place, so a
                    // panic can leave it half-advanced (a file entry removed,
                    // offsets moved) and the next export would store that.
                    // Rebuild it from the cursors the engine last accepted;
                    // with none to go back to, switch it off instead.
                    let rebuilt = match &slot.accepted {
                        Some(accepted) => slot.provider.restore_cursors(accepted).is_ok(),
                        None => false,
                    };
                    slot.disabled = !rebuilt;
                    let detail = if rebuilt {
                        "the provider panicked; its cursors were rolled back"
                    } else {
                        "the provider panicked and is off for this session"
                    };
                    sink.send(SensorEvent::Usage(degraded(name, detail)))?;
                }
            }
        }
        Ok(())
    }

    /// Runs the worker on its own thread until the handle is dropped or the
    /// sink closes. The first scan and the first idle reading happen
    /// immediately.
    pub fn spawn(
        mut self,
        sink: impl SensorSink + Send + 'static,
        config: SensorConfig,
    ) -> SensorHandle {
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let idle_interval = config.idle_interval.max(Duration::from_millis(1));
        let scan_interval = config.scan_interval.max(Duration::from_millis(1));

        let thread = thread::Builder::new()
            .name("sensors".into())
            .spawn(move || {
                let origin = Instant::now();
                let mut next_idle = origin;
                let mut next_scan = origin;
                loop {
                    let now = Instant::now();
                    if now >= next_idle {
                        next_idle = now + idle_interval;
                        let now_ms = i64::try_from(now.duration_since(origin).as_millis())
                            .unwrap_or(i64::MAX);
                        if self.poll_idle(now_ms, &sink).is_err() {
                            return;
                        }
                    }
                    if now >= next_scan {
                        next_scan = Instant::now() + scan_interval;
                        if self.scan_providers(&sink).is_err() {
                            return;
                        }
                    }
                    let wait = next_idle
                        .min(next_scan)
                        .saturating_duration_since(Instant::now());
                    match stop_rx.recv_timeout(wait) {
                        Err(RecvTimeoutError::Timeout) => {}
                        // A message or a dropped handle both mean "stop".
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            })
            .expect("the OS refused to start the sensor thread");

        SensorHandle {
            stop: Some(stop_tx),
            thread: Some(thread),
        }
    }
}

/// Owns the sensor thread; dropping it stops and joins the thread.
pub struct SensorHandle {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for SensorHandle {
    fn drop(&mut self) {
        // Dropping the sender wakes the thread out of its wait.
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A scan report that carries no usage and no cursors, only a warning.
fn degraded(name: &'static str, detail: &str) -> ProviderScan {
    ProviderScan {
        name,
        usage: TokenUsage::default(),
        status: ProviderStatus::Degraded(detail.to_owned()),
        files_read: 0,
        skipped_records: 0,
        cursors: None,
    }
}
