//! macOS: `CGEventSourceSecondsSinceLastEventType` over the combined session
//! state. It only reports a time since the last event; it does not install an
//! event tap, so no Input Monitoring / Accessibility prompt is expected.
//! Not yet confirmed on a real machine (see the spike result table): if it
//! does prompt, this file is reopened before the UI phase.

use std::time::Duration;

use super::{IdleError, IdleKind, IdleSource};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(state_id: i32, event_type: u32) -> f64;
}

/// `kCGEventSourceStateCombinedSessionState`.
const COMBINED_SESSION_STATE: i32 = 0;
/// `kCGAnyInputEventType` (`~0`).
const ANY_INPUT_EVENT_TYPE: u32 = u32::MAX;

pub(super) struct MacOsIdle;

impl MacOsIdle {
    pub(super) fn new() -> Self {
        Self
    }
}

impl IdleSource for MacOsIdle {
    fn kind(&self) -> IdleKind {
        IdleKind::MacOs
    }

    fn idle_for(&mut self) -> Result<Duration, IdleError> {
        // SAFETY: plain C function taking two integers and returning a double.
        let seconds = unsafe {
            CGEventSourceSecondsSinceLastEventType(COMBINED_SESSION_STATE, ANY_INPUT_EVENT_TYPE)
        };
        seconds_to_duration(seconds)
    }
}

fn seconds_to_duration(seconds: f64) -> Result<Duration, IdleError> {
    if seconds.is_finite() && seconds >= 0.0 {
        Ok(Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX))
    } else {
        Err(IdleError::Read(format!("unexpected idle value {seconds}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_valid_seconds() {
        assert_eq!(seconds_to_duration(1.5), Ok(Duration::from_millis(1_500)));
        assert_eq!(seconds_to_duration(0.0), Ok(Duration::ZERO));
    }

    #[test]
    fn rejects_negative_and_non_finite_values() {
        assert!(seconds_to_duration(-1.0).is_err());
        assert!(seconds_to_duration(f64::NAN).is_err());
        assert!(seconds_to_duration(f64::INFINITY).is_err());
    }
}
