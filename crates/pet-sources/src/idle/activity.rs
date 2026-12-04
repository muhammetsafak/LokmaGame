//! Pure idle/active bookkeeping: no OS calls, no clock reads.
//!
//! [`ActivityMeter`] turns a stream of idle readings into the activity samples
//! `pet-core` consumes. [`IdleClock`] turns idle/resume notifications into an
//! idle duration for event-based sources.

use std::time::Duration;

use pet_core::Event;

use super::IdleError;

/// What the user is doing, as far as the idle source can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityStatus {
    /// Idle time is below the threshold.
    Active,
    /// Idle time reached the threshold.
    Idle,
    /// The reading failed or the source is unavailable (UI badge: "activity
    /// cannot be measured").
    Unavailable,
}

/// Result of feeding one reading to an [`ActivityMeter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    pub status: ActivityStatus,
    /// The event to hand to `pet_core::apply`; `None` for the first reading
    /// after start or after a failed reading (no span to measure yet).
    pub sample: Option<Event>,
}

/// Converts periodic idle readings into `Event::ActivitySample`s.
///
/// The caller supplies a monotonic timestamp with every reading, so the meter
/// is deterministic. Whether a span *earns points* stays `pet-core`'s call
/// (`Rules::idle_threshold_ms`, `max_activity_sample_ms`); the meter only
/// measures spans, discards the ones it cannot trust, and reports the
/// [`ActivityStatus`] against its own copy of the threshold for display.
///
/// Poll at least every `Rules::max_activity_sample_ms`, or `pet-core` will
/// truncate each span and active time is lost.
#[derive(Debug, Clone)]
pub struct ActivityMeter {
    idle_threshold: Duration,
    last_reading_ms: Option<i64>,
}

impl ActivityMeter {
    /// `idle_threshold` should equal `Rules::idle_threshold_ms`.
    pub fn new(idle_threshold: Duration) -> Self {
        Self {
            idle_threshold,
            last_reading_ms: None,
        }
    }

    /// Feeds one reading taken at `now_ms` (monotonic milliseconds).
    ///
    /// - The first reading, and the first one after a failed reading, only
    ///   anchors the clock: the span across a failure is not measured.
    /// - A `now_ms` earlier than the previous reading (clock anomaly) yields a
    ///   zero-length span and re-anchors.
    pub fn observe(&mut self, now_ms: i64, reading: Result<Duration, IdleError>) -> Observation {
        let idle = match reading {
            Ok(idle) => idle,
            Err(_) => {
                self.last_reading_ms = None;
                return Observation {
                    status: ActivityStatus::Unavailable,
                    sample: None,
                };
            }
        };
        let status = if idle >= self.idle_threshold {
            ActivityStatus::Idle
        } else {
            ActivityStatus::Active
        };
        let idle_ms = u64::try_from(idle.as_millis()).unwrap_or(u64::MAX);
        let sample = self.last_reading_ms.map(|previous| Event::ActivitySample {
            elapsed_ms: now_ms.saturating_sub(previous).max(0),
            idle_ms,
        });
        self.last_reading_ms = Some(now_ms);
        Observation { status, sample }
    }

    /// The session is locked: no span is measured and the anchor is dropped,
    /// so the first reading after the unlock only re-anchors (the time spent
    /// locked never reaches `pet-core`). The status is [`ActivityStatus::Idle`]:
    /// the user is away, which is a different thing from "cannot be measured".
    pub fn pause(&mut self) -> Observation {
        self.last_reading_ms = None;
        Observation {
            status: ActivityStatus::Idle,
            sample: None,
        }
    }
}

/// Idle duration derived from `ext-idle-notify`-style notifications.
///
/// The compositor says "no input for `timeout`" (idled) and "input again"
/// (resumed); it never says how long the user has been active. So while not
/// idle the clock reports [`Duration::ZERO`] (idle is somewhere below
/// `timeout`), and once idled it reports `timeout + time since the idled
/// notification`, which approximates the idle age.
///
/// The caller stamps `on_idled` when it *dispatches* the notification, not
/// when the compositor sent it, so the value can lag the true idle age by up
/// to one polling interval. Good enough to compare against the threshold;
/// do not show it as an exact number.
#[derive(Debug, Clone)]
pub struct IdleClock {
    timeout: Duration,
    idled_at: Option<Duration>,
}

impl IdleClock {
    /// `timeout` is the idle threshold the notification was registered with.
    /// The user is assumed active at creation.
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            idled_at: None,
        }
    }

    /// The compositor reported `timeout` of inactivity; `now` is the
    /// monotonic time of the notification.
    pub fn on_idled(&mut self, now: Duration) {
        self.idled_at = Some(now);
    }

    /// The compositor reported input after an idle period.
    pub fn on_resumed(&mut self) {
        self.idled_at = None;
    }

    /// Current idle duration at monotonic time `now`.
    pub fn idle_for(&self, now: Duration) -> Duration {
        match self.idled_at {
            Some(idled_at) => self.timeout + now.saturating_sub(idled_at),
            None => Duration::ZERO,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pet_core::{PetState, Rules, apply};

    const THRESHOLD: Duration = Duration::from_secs(60);

    fn secs(s: u64) -> Result<Duration, IdleError> {
        Ok(Duration::from_secs(s))
    }

    fn sample(elapsed_ms: i64, idle_ms: u64) -> Option<Event> {
        Some(Event::ActivitySample {
            elapsed_ms,
            idle_ms,
        })
    }

    #[test]
    fn first_reading_only_anchors() {
        let mut meter = ActivityMeter::new(THRESHOLD);
        let first = meter.observe(1_000, secs(2));
        assert_eq!(first.status, ActivityStatus::Active);
        assert_eq!(first.sample, None);
    }

    #[test]
    fn later_readings_measure_the_span_between_them() {
        let mut meter = ActivityMeter::new(THRESHOLD);
        meter.observe(0, secs(1));
        let second = meter.observe(5_000, secs(3));
        assert_eq!(second.status, ActivityStatus::Active);
        assert_eq!(second.sample, sample(5_000, 3_000));
        let third = meter.observe(10_250, secs(0));
        assert_eq!(third.sample, sample(5_250, 0));
    }

    #[test]
    fn status_flips_at_the_threshold_and_back() {
        let mut meter = ActivityMeter::new(THRESHOLD);
        meter.observe(0, secs(0));
        assert_eq!(
            meter.observe(5_000, secs(59)).status,
            ActivityStatus::Active
        );
        let idle = meter.observe(10_000, secs(60));
        assert_eq!(idle.status, ActivityStatus::Idle);
        // The sample is still produced; pet-core decides it earns nothing.
        assert_eq!(idle.sample, sample(5_000, 60_000));
        assert_eq!(
            meter.observe(15_000, secs(0)).status,
            ActivityStatus::Active
        );
    }

    #[test]
    fn failed_reading_reports_unavailable_and_skips_the_gap() {
        let mut meter = ActivityMeter::new(THRESHOLD);
        meter.observe(0, secs(0));
        let failed = meter.observe(5_000, Err(IdleError::Read("boom".into())));
        assert_eq!(failed.status, ActivityStatus::Unavailable);
        assert_eq!(failed.sample, None);
        // Recovery only re-anchors: the 25 s across the failure is not counted.
        let recovered = meter.observe(30_000, secs(1));
        assert_eq!(recovered.status, ActivityStatus::Active);
        assert_eq!(recovered.sample, None);
        assert_eq!(meter.observe(35_000, secs(1)).sample, sample(5_000, 1_000));
    }

    #[test]
    fn permanently_unavailable_source_never_samples() {
        let mut meter = ActivityMeter::new(THRESHOLD);
        for tick in 0..5 {
            let observed = meter.observe(tick * 5_000, Err(IdleError::Unavailable("none".into())));
            assert_eq!(observed.status, ActivityStatus::Unavailable);
            assert_eq!(observed.sample, None);
        }
    }

    #[test]
    fn pause_yields_no_sample_and_the_resume_only_anchors() {
        let mut meter = ActivityMeter::new(THRESHOLD);
        meter.observe(0, secs(1));
        let paused = meter.pause();
        assert_eq!(paused.status, ActivityStatus::Idle);
        assert_eq!(paused.sample, None);
        // The 10 minutes spent locked are not measured.
        let resumed = meter.observe(600_000, secs(0));
        assert_eq!(resumed.status, ActivityStatus::Active);
        assert_eq!(resumed.sample, None);
        assert_eq!(meter.observe(605_000, secs(1)).sample, sample(5_000, 1_000));
    }

    #[test]
    fn clock_going_backwards_yields_zero_span_and_reanchors() {
        let mut meter = ActivityMeter::new(THRESHOLD);
        meter.observe(10_000, secs(0));
        assert_eq!(meter.observe(4_000, secs(0)).sample, sample(0, 0));
        assert_eq!(meter.observe(9_000, secs(0)).sample, sample(5_000, 0));
    }

    #[test]
    fn huge_idle_values_saturate_instead_of_overflowing() {
        let mut meter = ActivityMeter::new(THRESHOLD);
        meter.observe(0, secs(0));
        let observed = meter.observe(5_000, Ok(Duration::MAX));
        assert_eq!(observed.status, ActivityStatus::Idle);
        assert_eq!(observed.sample, sample(5_000, u64::MAX));
    }

    #[test]
    fn active_stretch_earns_points_in_the_core() {
        let rules = Rules::default();
        let mut state = PetState::new(&rules);
        let mut meter = ActivityMeter::new(Duration::from_millis(rules.idle_threshold_ms));
        let mut earned = 0;
        // 10 minutes of activity sampled every 5 s ...
        for tick in 0..=120 {
            let observed = meter.observe(tick * 5_000, secs(1));
            if let Some(event) = observed.sample {
                earned += apply(&mut state, &rules, &event);
            }
        }
        // ... then 10 minutes away.
        for tick in 121..=240 {
            let observed = meter.observe(tick * 5_000, Ok(Duration::from_secs(600)));
            if let Some(event) = observed.sample {
                earned += apply(&mut state, &rules, &event);
            }
        }
        assert_eq!(earned, 600_000 / rules.active_ms_per_point);
    }

    #[test]
    fn idle_clock_reports_zero_while_active() {
        let clock = IdleClock::new(THRESHOLD);
        assert_eq!(clock.idle_for(Duration::from_secs(500)), Duration::ZERO);
    }

    #[test]
    fn idle_clock_counts_from_the_threshold_once_idled() {
        let mut clock = IdleClock::new(THRESHOLD);
        clock.on_idled(Duration::from_secs(100));
        assert_eq!(clock.idle_for(Duration::from_secs(100)), THRESHOLD);
        assert_eq!(
            clock.idle_for(Duration::from_secs(130)),
            Duration::from_secs(90)
        );
    }

    #[test]
    fn idle_clock_resets_on_resume() {
        let mut clock = IdleClock::new(THRESHOLD);
        clock.on_idled(Duration::from_secs(100));
        clock.on_resumed();
        assert_eq!(clock.idle_for(Duration::from_secs(200)), Duration::ZERO);
        clock.on_idled(Duration::from_secs(300));
        assert_eq!(
            clock.idle_for(Duration::from_secs(301)),
            Duration::from_secs(61)
        );
    }

    #[test]
    fn idle_clock_tolerates_a_now_before_the_notification() {
        let mut clock = IdleClock::new(THRESHOLD);
        clock.on_idled(Duration::from_secs(100));
        assert_eq!(clock.idle_for(Duration::from_secs(90)), THRESHOLD);
    }
}
