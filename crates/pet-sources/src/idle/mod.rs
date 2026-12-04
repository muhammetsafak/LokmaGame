//! OS idle time: "how long since the last user input".
//!
//! Each platform answers through a different API, selected with `cfg`:
//!
//! | Platform | Source | [`IdleKind`] |
//! |---|---|---|
//! | Windows | `GetLastInputInfo` | `Win32` |
//! | macOS | `CGEventSourceSecondsSinceLastEventType` | `MacOs` |
//! | Linux X11 | XScreenSaver extension | `X11` |
//! | Linux Wayland | `ext-idle-notify-v1` | `ExtIdleNotify` |
//!
//! Only Windows also answers [`IdleSource::session_locked`] (a query, not an
//! event listener); elsewhere it stays `None`.
//!
//! Where none of these works the source is [`IdleKind::Unavailable`]: the app
//! keeps running, activity points just do not accrue. No API here listens to
//! input events.

mod activity;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod x11;

use std::fmt;
use std::time::Duration;

pub use activity::{ActivityMeter, ActivityStatus, IdleClock, Observation};

/// Why an idle reading could not be produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdleError {
    /// This session offers no idle API (no display server, a compositor
    /// without `ext-idle-notify-v1`, an unsupported OS). Permanent for the
    /// life of the source; do not retry.
    Unavailable(String),
    /// A single reading failed (lost connection, API error). A later reading
    /// may succeed.
    Read(String),
}

impl fmt::Display for IdleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(reason) => write!(f, "idle time unavailable: {reason}"),
            Self::Read(reason) => write!(f, "idle time read failed: {reason}"),
        }
    }
}

impl std::error::Error for IdleError {}

/// Which mechanism backs an [`IdleSource`]; stable strings for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleKind {
    Win32,
    MacOs,
    X11,
    ExtIdleNotify,
    Unavailable,
}

impl IdleKind {
    /// Short identifier for logs and the UI badge.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Win32 => "win32",
            Self::MacOs => "macos",
            Self::X11 => "x11",
            Self::ExtIdleNotify => "ext-idle-notify",
            Self::Unavailable => "unavailable",
        }
    }
}

/// A source of "time since the last user input".
///
/// `Send` so the host can own it on a sensor thread.
pub trait IdleSource: Send {
    fn kind(&self) -> IdleKind;

    /// Time since the last user input.
    ///
    /// Polling sources (`Win32`, `MacOs`, `X11`) report the real value.
    /// The event-based `ExtIdleNotify` source is configured with the idle
    /// threshold and can only tell "not idle yet" from "idle for at least
    /// the threshold": it reports [`Duration::ZERO`] while the user is
    /// active and `threshold + time since the idle notification` once idle.
    /// Compare the result against the same threshold, never read it as an
    /// exact age.
    fn idle_for(&mut self) -> Result<Duration, IdleError>;

    /// Whether the user session is locked (lock screen up).
    ///
    /// `Some(true)` / `Some(false)` when the platform can tell; `None` when it
    /// cannot (unsupported platform, API error). Callers treat `None` like
    /// "not locked". Only the Windows source answers today (ADR-016).
    fn session_locked(&mut self) -> Option<bool> {
        None
    }
}

/// A source that never produces a reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnavailableSource {
    reason: String,
}

impl UnavailableSource {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    /// Why no idle API is available.
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

impl IdleSource for UnavailableSource {
    fn kind(&self) -> IdleKind {
        IdleKind::Unavailable
    }

    fn idle_for(&mut self) -> Result<Duration, IdleError> {
        Err(IdleError::Unavailable(self.reason.clone()))
    }
}

/// Opens the idle source for the current platform and session.
///
/// Never fails: when the session has no idle API the result is an
/// [`UnavailableSource`] (inspect [`IdleSource::kind`]).
///
/// `idle_threshold` is the host's "user is idle" cut-off (`Rules::idle_threshold_ms`).
/// Only the event-based Wayland source needs it; the others ignore it.
pub fn system_idle_source(idle_threshold: Duration) -> Box<dyn IdleSource> {
    #[cfg(windows)]
    {
        let _ = idle_threshold;
        Box::new(windows::Win32Idle::new())
    }
    #[cfg(target_os = "macos")]
    {
        let _ = idle_threshold;
        Box::new(macos::MacOsIdle::new())
    }
    #[cfg(target_os = "linux")]
    {
        linux_source(idle_threshold)
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = idle_threshold;
        Box::new(UnavailableSource::new("unsupported operating system"))
    }
}

#[cfg(target_os = "linux")]
fn linux_source(idle_threshold: Duration) -> Box<dyn IdleSource> {
    let env = |name: &str| std::env::var(name).ok();
    let session = detect_linux_session(
        env("XDG_SESSION_TYPE").as_deref(),
        env("WAYLAND_DISPLAY").as_deref(),
        env("DISPLAY").as_deref(),
    );
    match session {
        LinuxSession::Wayland => match wayland::WaylandIdle::connect(idle_threshold) {
            Ok(source) => Box::new(source),
            Err(error) => Box::new(UnavailableSource::new(error)),
        },
        LinuxSession::X11 => match x11::X11Idle::connect() {
            Ok(source) => Box::new(source),
            Err(error) => Box::new(UnavailableSource::new(error)),
        },
        LinuxSession::None => Box::new(UnavailableSource::new(
            "no graphical session (neither WAYLAND_DISPLAY nor DISPLAY is set)",
        )),
    }
}

/// Which display-server family a Linux session uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum LinuxSession {
    Wayland,
    X11,
    None,
}

/// Picks the idle mechanism from the session environment.
///
/// A Wayland session is deliberately *not* answered through XWayland's
/// XScreenSaver: XWayland only sees input delivered to X clients, so it would
/// report "idle" while the user works in native Wayland apps. On a Wayland
/// session without `ext-idle-notify-v1` the source is `Unavailable` instead.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn detect_linux_session(
    xdg_session_type: Option<&str>,
    wayland_display: Option<&str>,
    display: Option<&str>,
) -> LinuxSession {
    let set = |value: Option<&str>| value.is_some_and(|v| !v.is_empty());
    match xdg_session_type {
        Some("wayland") => LinuxSession::Wayland,
        Some("x11") if set(display) => LinuxSession::X11,
        Some("x11") => LinuxSession::None,
        _ if set(wayland_display) => LinuxSession::Wayland,
        _ if set(display) => LinuxSession::X11,
        _ => LinuxSession::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_type_wins_over_display_variables() {
        assert_eq!(
            detect_linux_session(Some("wayland"), Some("wayland-0"), Some(":0")),
            LinuxSession::Wayland
        );
        assert_eq!(
            detect_linux_session(Some("x11"), Some("wayland-0"), Some(":0")),
            LinuxSession::X11
        );
    }

    #[test]
    fn x11_session_without_display_has_no_source() {
        assert_eq!(
            detect_linux_session(Some("x11"), None, None),
            LinuxSession::None
        );
    }

    #[test]
    fn unknown_session_type_falls_back_to_display_variables() {
        assert_eq!(
            detect_linux_session(Some("tty"), Some("wayland-0"), Some(":0")),
            LinuxSession::Wayland
        );
        assert_eq!(
            detect_linux_session(None, None, Some(":0")),
            LinuxSession::X11
        );
        assert_eq!(
            detect_linux_session(None, Some(""), Some("")),
            LinuxSession::None
        );
    }

    #[test]
    fn unavailable_source_reports_its_reason() {
        let mut source = UnavailableSource::new("no compositor support");
        assert_eq!(source.kind(), IdleKind::Unavailable);
        assert_eq!(
            source.idle_for(),
            Err(IdleError::Unavailable("no compositor support".into()))
        );
        assert_eq!(source.reason(), "no compositor support");
    }

    #[test]
    fn session_lock_is_unknown_by_default() {
        let mut source = UnavailableSource::new("no compositor support");
        assert_eq!(source.session_locked(), None);
    }

    #[test]
    fn kind_strings_are_stable() {
        assert_eq!(IdleKind::Win32.as_str(), "win32");
        assert_eq!(IdleKind::MacOs.as_str(), "macos");
        assert_eq!(IdleKind::X11.as_str(), "x11");
        assert_eq!(IdleKind::ExtIdleNotify.as_str(), "ext-idle-notify");
        assert_eq!(IdleKind::Unavailable.as_str(), "unavailable");
    }

    #[test]
    fn system_source_never_panics() {
        let mut source = system_idle_source(Duration::from_secs(60));
        // Headless CI may be `Unavailable`; both outcomes are valid.
        if source.idle_for().is_ok() {
            assert_ne!(source.kind(), IdleKind::Unavailable);
        }
    }
}
