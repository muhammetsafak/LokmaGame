//! Windows: `GetLastInputInfo` (session-wide, no permission, no hook).

use std::time::Duration;

use windows_sys::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
    WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
};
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

    fn session_locked(&mut self) -> Option<bool> {
        query_session_flags().and_then(lock_state_from_flags)
    }
}

/// Reads `SessionFlags` of the current session through
/// `WTSQuerySessionInformationW(WTSSessionInfoEx)`. A plain query: no hook, no
/// window, no session-change subscription. Any failure is `None`.
fn query_session_flags() -> Option<i32> {
    let mut buffer: *mut u16 = std::ptr::null_mut();
    let mut returned: u32 = 0;
    // SAFETY: `buffer` and `returned` are valid out-pointers for the call. On
    // success the API stores a buffer it allocated; it is released below.
    let ok = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut returned,
        )
    };
    if ok == 0 || buffer.is_null() {
        return None;
    }
    let flags = if returned as usize >= size_of::<WTSINFOEXW>() {
        // SAFETY: the API returned at least `size_of::<WTSINFOEXW>()` bytes at
        // `buffer`; `read_unaligned` makes no alignment assumption. The union
        // field is only read when `Level` says it is the level-1 layout.
        let info = unsafe { buffer.cast::<WTSINFOEXW>().read_unaligned() };
        if info.Level == 1 {
            // SAFETY: level 1 is the active union member.
            Some(unsafe { info.Data.WTSInfoExLevel1.SessionFlags })
        } else {
            None
        }
    } else {
        None
    };
    // SAFETY: `buffer` came from WTSQuerySessionInformationW and is freed once.
    unsafe { WTSFreeMemory(buffer.cast()) };
    flags
}

/// Maps `WTSINFOEX_LEVEL1.SessionFlags` to a lock state. Anything other than
/// the two documented values (including `WTS_SESSIONSTATE_UNKNOWN`) is unknown.
///
/// Windows 7 / Server 2008 R2 report the two values the other way round; this
/// app targets Windows 10+, where the documented meaning holds.
fn lock_state_from_flags(flags: i32) -> Option<bool> {
    match u32::try_from(flags) {
        Ok(WTS_SESSIONSTATE_LOCK) => Some(true),
        Ok(WTS_SESSIONSTATE_UNLOCK) => Some(false),
        _ => None,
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
    fn session_flags_map_to_lock_state() {
        assert_eq!(lock_state_from_flags(0), Some(true));
        assert_eq!(lock_state_from_flags(1), Some(false));
        // WTS_SESSIONSTATE_UNKNOWN (0xFFFFFFFF as i32) and undocumented values.
        assert_eq!(lock_state_from_flags(-1), None);
        assert_eq!(lock_state_from_flags(2), None);
    }

    #[test]
    fn queries_the_lock_state_without_panicking() {
        // The screen may be locked while this runs: only the call is checked,
        // never the value.
        let mut source = Win32Idle::new();
        let _ = source.session_locked();
    }

    #[test]
    fn reads_idle_time_from_the_os() {
        let mut source = Win32Idle::new();
        assert_eq!(source.kind(), IdleKind::Win32);
        assert!(source.idle_for().is_ok());
    }
}
