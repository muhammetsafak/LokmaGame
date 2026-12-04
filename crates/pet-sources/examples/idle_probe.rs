//! Prints the OS idle time once per second.
//!
//! ```text
//! cargo run -p pet-sources --example idle_probe            # until Ctrl+C
//! cargo run -p pet-sources --example idle_probe -- 10      # 10 readings, then exit
//! ```
//!
//! Hands off the keyboard and mouse: `idle` grows. Touch either: it drops to
//! 0 (on Wayland only `idle` >= 60 s and 0 are distinguishable, see
//! `IdleSource::idle_for`).
//!
//! `locked` is `Some(true)` while the session is locked (Windows only; Win+L,
//! then unlock again); `None` where the platform cannot tell. While locked the
//! meter is paused: `span` stays `-` and the first reading after the unlock
//! only re-anchors.

use std::thread;
use std::time::{Duration, Instant};

use pet_core::{Event, Rules};
use pet_sources::{ActivityMeter, system_idle_source};

fn main() {
    let max_readings: Option<u64> = std::env::args().nth(1).and_then(|arg| arg.parse().ok());

    let rules = Rules::default();
    let threshold = Duration::from_millis(rules.idle_threshold_ms);
    let mut source = system_idle_source(threshold);
    let mut meter = ActivityMeter::new(threshold);
    println!(
        "idle source: {} (idle threshold {} s)",
        source.kind().as_str(),
        threshold.as_secs()
    );

    let started = Instant::now();
    let mut readings = 0;
    loop {
        let now_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let reading = source.idle_for();
        let shown = match &reading {
            Ok(idle) => format!("{:.1} s", idle.as_secs_f64()),
            Err(error) => error.to_string(),
        };
        let locked = source.session_locked();
        let observation = if locked == Some(true) {
            meter.pause()
        } else {
            meter.observe(now_ms, reading)
        };
        let span = match observation.sample {
            Some(Event::ActivitySample { elapsed_ms, .. }) => format!("{elapsed_ms} ms"),
            _ => "-".to_string(),
        };
        println!(
            "t={:>4} s  idle={shown}  locked={locked:?}  status={:?}  span={span}",
            started.elapsed().as_secs(),
            observation.status
        );

        readings += 1;
        if max_readings.is_some_and(|max| readings >= max) {
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }
}
