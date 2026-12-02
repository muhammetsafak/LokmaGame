//! Windows: `GetLastInputInfo` (session-wide, no permission, no hook).

use std::time::Duration;

use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

use super::{IdleError, IdleKind, IdleSource};

pub(super) struct Win32Idle;

impl Win32Idle {
    pub(super) fn new() -> Self {
        Self
    }
}

impl IdleSource for Win32Idle {
    fn kind(&self) -> IdleKind {
        IdleKind::Win32
    }

    fn idle_for(&mut self) -> Result<Duration, IdleError> {
        let mut info = LASTINPUTINFO {
            cbSize: size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        // SAFETY: `info` is a valid, correctly sized LASTINPUTINFO that lives
        // for the duration of the call.
        if unsafe { GetLastInputInfo(&mut info) } == 0 {
            return Err(IdleError::Read("GetLastInputInfo failed".into()));
        }
        // SAFETY: no arguments, no preconditions.
        let now = unsafe { GetTickCount() };
        Ok(tick_difference(now, info.dwTime))
    }
}

/// Elapsed time between two 32-bit tick counts. The counter wraps every
/// ~49.7 days; `wrapping_sub` keeps the difference right across the wrap.
fn tick_difference(now: u32, last_input: u32) -> Duration {
    Duration::from_millis(u64::from(now.wrapping_sub(last_input)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_difference_is_plain_subtraction() {
        assert_eq!(tick_difference(5_000, 2_000), Duration::from_millis(3_000));
        assert_eq!(tick_difference(7, 7), Duration::ZERO);
    }

    #[test]
    fn tick_difference_survives_counter_wrap() {
        // Input 1 s before the wrap, now 2 s after it.
        assert_eq!(
            tick_difference(2_000, u32::MAX - 999),
            Duration::from_millis(3_000)
        );
    }

    #[test]
    fn reads_idle_time_from_the_os() {
        let mut source = Win32Idle::new();
        assert_eq!(source.kind(), IdleKind::Win32);
        assert!(source.idle_for().is_ok());
    }
}
