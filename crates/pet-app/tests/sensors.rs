//! Sensor worker idle polling with a fake idle source, focused on the session
//! lock signal (ADR-016): while locked no sample reaches the core.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::Duration;

use pet_app::engine::SensorEvent;
use pet_app::sensors::{SensorSink, SensorWorker, SinkClosed};
use pet_core::{Event, Rules};
use pet_sources::{ActivityStatus, IdleError, IdleKind, IdleSource, Observation};

/// An idle source that answers from scripted lock states; the idle time is
/// fixed. `None` in the script means "the platform cannot tell".
struct FakeIdle {
    idle: Duration,
    locks: VecDeque<Option<bool>>,
}

impl FakeIdle {
    fn new(idle: Duration, locks: impl IntoIterator<Item = Option<bool>>) -> Self {
        Self {
            idle,
            locks: locks.into_iter().collect(),
        }
    }
}

impl IdleSource for FakeIdle {
    fn kind(&self) -> IdleKind {
        IdleKind::Win32
    }

    fn idle_for(&mut self) -> Result<Duration, IdleError> {
        Ok(self.idle)
    }

    fn session_locked(&mut self) -> Option<bool> {
        self.locks.pop_front().flatten()
    }
}

/// A source that does not override `session_locked` at all, so `poll_idle`
/// goes through the trait's default body.
struct NoLockIdle {
    idle: Duration,
}

impl IdleSource for NoLockIdle {
    fn kind(&self) -> IdleKind {
        IdleKind::Win32
    }

    fn idle_for(&mut self) -> Result<Duration, IdleError> {
        Ok(self.idle)
    }
}

#[derive(Default)]
struct VecSink {
    events: RefCell<Vec<SensorEvent>>,
}

impl VecSink {
    fn observations(&self) -> Vec<Observation> {
        self.events
            .borrow()
            .iter()
            .map(|event| match event {
                SensorEvent::Activity { observation, .. } => *observation,
                SensorEvent::Usage(_) => panic!("unexpected usage event"),
            })
            .collect()
    }
}

impl SensorSink for VecSink {
    fn send(&self, event: SensorEvent) -> Result<(), SinkClosed> {
        self.events.borrow_mut().push(event);
        Ok(())
    }
}

fn worker(idle: impl IdleSource + 'static) -> SensorWorker {
    SensorWorker::new(
        Box::new(idle),
        &Rules::default(),
        Vec::new(),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
    )
}

fn sample(elapsed_ms: i64, idle_ms: u64) -> Option<Event> {
    Some(Event::ActivitySample {
        elapsed_ms,
        idle_ms,
    })
}

#[test]
fn locked_session_sends_no_sample() {
    let sink = VecSink::default();
    let mut worker = worker(FakeIdle::new(
        Duration::from_secs(1),
        [Some(false), Some(true), Some(true)],
    ));
    for tick in 0..3 {
        worker.poll_idle(tick * 5_000, &sink).unwrap();
    }
    let observed = sink.observations();
    // The first unlocked reading anchors; the locked ones carry no sample.
    assert_eq!(observed[0].sample, None);
    assert_eq!(observed[1].sample, None);
    assert_eq!(observed[2].sample, None);
    assert_eq!(observed[1].status, ActivityStatus::Idle);
}

#[test]
fn first_reading_after_unlock_only_anchors() {
    let sink = VecSink::default();
    let mut worker = worker(FakeIdle::new(
        Duration::from_secs(1),
        [
            Some(false),
            Some(false),
            Some(true),
            Some(false),
            Some(false),
        ],
    ));
    // Unlocked: anchor at 0, sample at 5 s.
    worker.poll_idle(0, &sink).unwrap();
    worker.poll_idle(5_000, &sink).unwrap();
    // Locked for ten minutes.
    worker.poll_idle(10_000, &sink).unwrap();
    // Unlocked again: re-anchor only, the locked time is not measured.
    worker.poll_idle(610_000, &sink).unwrap();
    worker.poll_idle(615_000, &sink).unwrap();

    let observed = sink.observations();
    assert_eq!(observed[1].sample, sample(5_000, 1_000));
    assert_eq!(observed[2].sample, None);
    assert_eq!(observed[3].sample, None);
    assert_eq!(observed[3].status, ActivityStatus::Active);
    assert_eq!(observed[4].sample, sample(5_000, 1_000));
}

#[test]
fn unknown_and_unlocked_behave_like_a_source_without_lock_support() {
    let script = [Some(false), None, Some(false), None];
    let with_lock = VecSink::default();
    let mut locked_aware = worker(FakeIdle::new(Duration::from_secs(2), script));
    let plain = VecSink::default();
    let mut unaware = worker(NoLockIdle {
        idle: Duration::from_secs(2),
    });
    for tick in 0..script.len() as i64 {
        locked_aware.poll_idle(tick * 5_000, &with_lock).unwrap();
        unaware.poll_idle(tick * 5_000, &plain).unwrap();
    }
    assert_eq!(with_lock.observations(), plain.observations());
    // And that behaviour is the plain one: anchor, then measured spans.
    let observed = plain.observations();
    assert_eq!(observed[0].sample, None);
    assert_eq!(observed[1].sample, sample(5_000, 2_000));
    assert_eq!(observed[3].sample, sample(5_000, 2_000));
}
