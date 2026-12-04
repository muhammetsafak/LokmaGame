//! The native window: its shape, where it sits and how that is remembered.
//!
//! The window is transparent, borderless, always on top and moved by dragging
//! anywhere on it (the drag itself is started in `ui/mod.rs`). Its position is
//! a persisted game fact: the UI reports it to the engine with
//! `Command::SetWindowPosition` and reads it back from the snapshot at the
//! next start. This module watches the position, debounces it and pulls a
//! remembered position back onto a screen when the monitor layout changed.

use std::time::{Duration, Instant};

use eframe::egui::{self, Pos2, Rect, Vec2, ViewportBuilder, ViewportCommand};

use crate::store::WindowPosition;

/// Logical size of the window; the character stage on top, the HUD card below
/// (header, experience, three needs and the streak, with room for a warning).
pub const WINDOW_SIZE: Vec2 = Vec2::new(236.0, 358.0);

/// A moved window is reported once it has stayed put for this long, so a drag
/// produces one command and not hundreds.
const SETTLE_AFTER: Duration = Duration::from_millis(600);

/// A move smaller than this (points) is noise.
const MOVE_EPSILON: f32 = 0.5;

/// Gap kept to the screen corner when the window is placed by default.
const DEFAULT_MARGIN: Vec2 = Vec2::new(32.0, 24.0);

/// Anything outside this range is a bogus position (a minimised window reports
/// `-32000` on Windows).
const SANE_COORDINATE: f32 = 30_000.0;

/// The window, restored to `saved` when there is one.
pub fn viewport(saved: Option<WindowPosition>, start_hidden: bool) -> ViewportBuilder {
    let mut builder = ViewportBuilder::default()
        .with_title("Lokma Game")
        .with_inner_size(WINDOW_SIZE)
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top()
        .with_taskbar(false)
        .with_visible(!start_hidden);
    if let Some(position) = saved.filter(|p| is_sane(p.x) && is_sane(p.y)) {
        builder = builder.with_position(Pos2::new(position.x, position.y));
    }
    builder
}

/// Environment variable that opts into the native Wayland backend on Linux.
/// Any value except empty or `0` turns it on.
#[cfg(target_os = "linux")]
pub const ENV_NATIVE_WAYLAND: &str = "LOKMAGAME_WAYLAND";

/// Whether the variable's value asks for native Wayland.
#[cfg(target_os = "linux")]
fn wants_native_wayland(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty() && value != "0")
}

/// Native window options. On Linux the X11 backend is forced: in a
/// Wayland session that means XWayland, where "always on top" works. Setting
/// `LOKMAGAME_WAYLAND=1` leaves the choice to winit (native Wayland in a
/// Wayland session), where "always on top" is not guaranteed.
pub fn native_options(viewport: ViewportBuilder) -> eframe::NativeOptions {
    #[allow(unused_mut)]
    let mut options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    #[cfg(target_os = "linux")]
    {
        let native_wayland = wants_native_wayland(std::env::var_os(ENV_NATIVE_WAYLAND).as_deref());
        if !native_wayland {
            options.event_loop_builder = Some(Box::new(|builder| {
                use winit::platform::x11::EventLoopBuilderExtX11;
                builder.with_x11();
            }));
        }
    }
    options
}

fn is_sane(coordinate: f32) -> bool {
    coordinate.is_finite() && coordinate.abs() < SANE_COORDINATE
}

// ---------------------------------------------------------------------------
// Screens
// ---------------------------------------------------------------------------

/// One monitor, in egui points (the window's own scale).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Screen {
    /// The whole monitor.
    pub frame: Rect,
    /// The monitor minus taskbars, docks and menu bars.
    pub work: Rect,
}

/// Where the window goes when nothing is remembered: the bottom-right corner
/// of the primary screen (the one holding the origin), clear of the taskbar.
pub fn default_position(screens: &[Screen], monitor: Vec2, size: Vec2) -> Pos2 {
    let work = screens
        .iter()
        .find(|screen| {
            // Half-open, so a neighbour whose edge touches the origin loses.
            let frame = screen.frame;
            frame.min.x <= 0.0 && 0.0 < frame.max.x && frame.min.y <= 0.0 && 0.0 < frame.max.y
        })
        .map(|screen| screen.work)
        // Without a monitor list, assume a monitor at the origin; the margin
        // keeps the window clear of a typical taskbar.
        .unwrap_or_else(|| Rect::from_min_size(Pos2::ZERO, monitor));
    Pos2::new(
        (work.max.x - size.x - DEFAULT_MARGIN.x).max(work.min.x),
        (work.max.y - size.y - DEFAULT_MARGIN.y).max(work.min.y),
    )
}

/// Moves `window` onto a screen if its centre is on none. A window that merely
/// hangs over an edge stays where the user left it. With no screens known
/// (platforms without a monitor query) the window is left alone.
pub fn fit_to_screens(window: Rect, screens: &[Screen]) -> Rect {
    if screens.is_empty() || screens.iter().any(|s| s.work.contains(window.center())) {
        return window;
    }
    let nearest = screens
        .iter()
        .min_by(|a, b| {
            let da = distance_to(a.work, window.center());
            let db = distance_to(b.work, window.center());
            da.total_cmp(&db)
        })
        .map(|screen| screen.work);
    let Some(work) = nearest else {
        return window;
    };
    let x = clamp_axis(window.min.x, window.width(), work.min.x, work.max.x);
    let y = clamp_axis(window.min.y, window.height(), work.min.y, work.max.y);
    Rect::from_min_size(Pos2::new(x, y), window.size())
}

fn clamp_axis(start: f32, length: f32, low: f32, high: f32) -> f32 {
    if length >= high - low {
        low
    } else {
        start.clamp(low, high - length)
    }
}

fn distance_to(rect: Rect, point: Pos2) -> f32 {
    let dx = (rect.min.x - point.x).max(point.x - rect.max.x).max(0.0);
    let dy = (rect.min.y - point.y).max(point.y - rect.max.y).max(0.0);
    dx.hypot(dy)
}

/// The monitors, scaled to points with the window's own scale factor. (A
/// setup mixing display scales is approximated by that single factor.)
#[cfg(windows)]
fn screens(pixels_per_point: f32) -> Vec<Screen> {
    use std::mem::size_of;
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    };

    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _dc: HDC,
        _clip: *mut RECT,
        data: LPARAM,
    ) -> i32 {
        // SAFETY: `data` is the `&mut Vec<(RECT, RECT)>` passed below, alive
        // for the whole synchronous enumeration.
        let found = unsafe { &mut *(data as *mut Vec<(RECT, RECT)>) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            rcWork: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            dwFlags: 0,
        };
        // SAFETY: `info` is a valid, correctly sized MONITORINFO.
        if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
            found.push((info.rcMonitor, info.rcWork));
        }
        1 // keep enumerating
    }

    let mut found: Vec<(RECT, RECT)> = Vec::new();
    // SAFETY: the callback only touches `found`, which outlives the call.
    let ok = unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(collect),
            &mut found as *mut Vec<(RECT, RECT)> as LPARAM,
        )
    };
    if ok == 0 {
        return Vec::new();
    }
    let scale = if pixels_per_point > 0.0 {
        pixels_per_point
    } else {
        1.0
    };
    let to_points = |r: RECT| {
        Rect::from_min_max(
            Pos2::new(r.left as f32 / scale, r.top as f32 / scale),
            Pos2::new(r.right as f32 / scale, r.bottom as f32 / scale),
        )
    };
    found
        .into_iter()
        .map(|(frame, work)| Screen {
            frame: to_points(frame),
            work: to_points(work),
        })
        .collect()
}

/// Monitor layout is only queried on Windows; elsewhere a remembered position
/// is trusted as long as it is finite.
#[cfg(not(windows))]
fn screens(_pixels_per_point: f32) -> Vec<Screen> {
    Vec::new()
}

// ---------------------------------------------------------------------------
// Position tracking
// ---------------------------------------------------------------------------

/// Watches the window position: places the window on first sight and reports
/// settled moves.
#[derive(Debug)]
pub struct PositionTracker {
    /// Position the engine already has (loaded or last sent).
    known: Option<Pos2>,
    /// Whether the window was restored from a saved position.
    restored: bool,
    placed: bool,
    last_seen: Option<Pos2>,
    moved_at: Option<Instant>,
    /// Where the monitor layout comes from (`screens`; a fixed list in tests).
    screens: fn(f32) -> Vec<Screen>,
}

impl PositionTracker {
    pub fn new(saved: Option<WindowPosition>) -> Self {
        Self::with_screens(saved, screens)
    }

    fn with_screens(saved: Option<WindowPosition>, screens: fn(f32) -> Vec<Screen>) -> Self {
        let saved = saved.filter(|p| is_sane(p.x) && is_sane(p.y));
        Self {
            known: saved.map(|p| Pos2::new(p.x, p.y)),
            restored: saved.is_some(),
            placed: false,
            last_seen: None,
            moved_at: None,
            screens,
        }
    }

    /// Call once per frame while the window is shown. Returns the position to
    /// send to the engine, if one has settled. May queue a viewport command
    /// that moves the window (first placement).
    pub fn update(&mut self, ctx: &egui::Context, now: Instant) -> Option<WindowPosition> {
        let (outer, monitor, scale, minimized) = ctx.input(|input| {
            let info = input.viewport();
            (
                info.outer_rect,
                info.monitor_size,
                info.native_pixels_per_point.unwrap_or(1.0),
                info.minimized == Some(true),
            )
        });
        let outer = outer?;
        if minimized || !is_sane(outer.min.x) || !is_sane(outer.min.y) {
            return None;
        }

        if !self.placed {
            let screens = (self.screens)(scale);
            let target = if self.restored {
                Some(fit_to_screens(outer, &screens).min)
            } else {
                // The monitor size is needed for the default corner.
                monitor.map(|monitor| default_position(&screens, monitor, outer.size()))
            };
            // `None`: the monitor is not known yet; try the next frame.
            let target = target?;
            self.placed = true;
            if (target - outer.min).length() > MOVE_EPSILON {
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(target));
                // Counts as a move: the corrected position gets saved.
                self.last_seen = Some(target);
                self.moved_at = Some(now);
            } else {
                self.last_seen = Some(outer.min);
            }
            return None;
        }

        let position = outer.min;
        if self
            .last_seen
            .is_none_or(|seen| (seen - position).length() > MOVE_EPSILON)
        {
            self.last_seen = Some(position);
            self.moved_at = Some(now);
            return None;
        }
        let settled = self
            .moved_at
            .is_some_and(|moved| now.duration_since(moved) >= SETTLE_AFTER);
        if settled {
            self.moved_at = None;
            return self.report(position);
        }
        None
    }

    /// The position to hand over when the app closes, if it has not been
    /// reported yet.
    pub fn flush(&mut self) -> Option<WindowPosition> {
        let seen = self.last_seen?;
        self.moved_at?;
        self.moved_at = None;
        self.report(seen)
    }

    fn report(&mut self, position: Pos2) -> Option<WindowPosition> {
        if self
            .known
            .is_some_and(|known| (known - position).length() <= MOVE_EPSILON)
        {
            return None;
        }
        self.known = Some(position);
        Some(WindowPosition {
            x: position.x,
            y: position.y,
        })
    }

    /// Whether a move is waiting to be reported (the UI keeps frames coming
    /// until it is).
    pub fn is_pending(&self) -> bool {
        self.moved_at.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Context, RawInput, ViewportId, ViewportInfo};

    fn screen(x: f32, y: f32, w: f32, h: f32, taskbar: f32) -> Screen {
        let frame = Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, h));
        let work = Rect::from_min_max(frame.min, Pos2::new(frame.max.x, frame.max.y - taskbar));
        Screen { frame, work }
    }

    fn window(x: f32, y: f32) -> Rect {
        Rect::from_min_size(Pos2::new(x, y), WINDOW_SIZE)
    }

    #[test]
    fn window_on_a_screen_is_left_alone() {
        let screens = [screen(0.0, 0.0, 1920.0, 1080.0, 40.0)];
        let w = window(400.0, 300.0);
        assert_eq!(fit_to_screens(w, &screens), w);
    }

    #[test]
    fn window_hanging_over_an_edge_stays_if_its_centre_is_on_screen() {
        let screens = [screen(0.0, 0.0, 1920.0, 1080.0, 40.0)];
        let w = window(-100.0, 300.0); // centre x = 18
        assert_eq!(fit_to_screens(w, &screens), w);
    }

    #[test]
    fn window_on_a_missing_monitor_is_pulled_to_the_nearest_screen() {
        // A second monitor to the right was unplugged; the saved x is past it.
        let screens = [screen(0.0, 0.0, 1920.0, 1080.0, 40.0)];
        let fitted = fit_to_screens(window(2500.0, 300.0), &screens);
        assert_eq!(fitted.min, Pos2::new(1920.0 - WINDOW_SIZE.x, 300.0));
    }

    #[test]
    fn negative_monitor_layouts_keep_their_origin() {
        let screens = [
            screen(-1920.0, 0.0, 1920.0, 1080.0, 0.0),
            screen(0.0, 0.0, 1920.0, 1080.0, 40.0),
        ];
        let w = window(-1500.0, 200.0);
        assert_eq!(fit_to_screens(w, &screens), w);
    }

    #[test]
    fn window_below_the_work_area_is_lifted_above_the_taskbar() {
        let screens = [screen(0.0, 0.0, 1920.0, 1080.0, 40.0)];
        let fitted = fit_to_screens(window(500.0, 1070.0), &screens);
        assert_eq!(fitted.min.y, 1040.0 - WINDOW_SIZE.y);
        assert_eq!(fitted.min.x, 500.0);
    }

    #[test]
    fn no_known_screens_means_no_correction() {
        let w = window(9000.0, 9000.0);
        assert_eq!(fit_to_screens(w, &[]), w);
    }

    #[test]
    fn default_position_is_the_primary_work_area_corner() {
        let screens = [
            screen(-1920.0, 0.0, 1920.0, 1080.0, 0.0),
            screen(0.0, 0.0, 1920.0, 1080.0, 40.0),
        ];
        let at = default_position(&screens, Vec2::new(1920.0, 1080.0), WINDOW_SIZE);
        assert_eq!(
            at,
            Pos2::new(
                1920.0 - WINDOW_SIZE.x - DEFAULT_MARGIN.x,
                1040.0 - WINDOW_SIZE.y - DEFAULT_MARGIN.y
            )
        );
    }

    #[test]
    fn default_position_falls_back_to_the_monitor_size() {
        let at = default_position(&[], Vec2::new(1280.0, 720.0), WINDOW_SIZE);
        assert_eq!(
            at,
            Pos2::new(
                1280.0 - WINDOW_SIZE.x - DEFAULT_MARGIN.x,
                720.0 - WINDOW_SIZE.y - DEFAULT_MARGIN.y
            )
        );
    }

    #[test]
    fn tiny_screen_does_not_push_the_window_off_its_origin() {
        let screens = [screen(0.0, 0.0, 200.0, 200.0, 0.0)];
        let fitted = fit_to_screens(window(900.0, 900.0), &screens);
        assert_eq!(fitted.min, Pos2::ZERO);
    }

    // -- PositionTracker ----------------------------------------------------

    fn one_screen(_scale: f32) -> Vec<Screen> {
        vec![screen(0.0, 0.0, 1920.0, 1080.0, 40.0)]
    }

    const MONITOR: Vec2 = Vec2::new(1920.0, 1080.0);

    /// Runs one egui frame in which the window sits at `at` (or nowhere), and
    /// returns what the tracker made of it plus the viewport commands queued
    /// during the frame.
    fn frame(
        ctx: &Context,
        tracker: &mut PositionTracker,
        at: Option<Pos2>,
        now: Instant,
    ) -> (Option<WindowPosition>, Vec<ViewportCommand>) {
        let mut input = RawInput::default();
        input.viewports.insert(
            ViewportId::ROOT,
            ViewportInfo {
                outer_rect: at.map(|at| Rect::from_min_size(at, WINDOW_SIZE)),
                monitor_size: Some(MONITOR),
                native_pixels_per_point: Some(1.0),
                minimized: Some(false),
                ..Default::default()
            },
        );
        let mut reported = None;
        let mut output = ctx.run_ui(input, |ui| {
            reported = tracker.update(ui.ctx(), now);
        });
        output.textures_delta.clear(); // nothing is painted in these tests
        // egui queues commands of its own (theme, ...); only moves matter here.
        let commands = output
            .viewport_output
            .get(&ViewportId::ROOT)
            .map(|viewport| viewport.commands.clone())
            .unwrap_or_default()
            .into_iter()
            .filter(|command| matches!(command, ViewportCommand::OuterPosition(_)))
            .collect();
        (reported, commands)
    }

    fn saved(x: f32, y: f32) -> Option<WindowPosition> {
        Some(WindowPosition { x, y })
    }

    #[test]
    fn a_restored_window_on_screen_is_neither_moved_nor_reported() {
        let ctx = Context::default();
        let mut tracker = PositionTracker::with_screens(saved(400.0, 300.0), one_screen);
        let start = Instant::now();
        for step in 0..5 {
            let (reported, commands) = frame(
                &ctx,
                &mut tracker,
                Some(Pos2::new(400.0, 300.0)),
                start + Duration::from_secs(step),
            );
            assert_eq!(reported, None);
            assert!(commands.is_empty());
        }
        assert!(!tracker.is_pending());
        assert_eq!(tracker.flush(), None);
    }

    #[test]
    fn a_moved_window_is_reported_once_after_it_settles() {
        let ctx = Context::default();
        let mut tracker = PositionTracker::with_screens(saved(400.0, 300.0), one_screen);
        let t0 = Instant::now();
        frame(&ctx, &mut tracker, Some(Pos2::new(400.0, 300.0)), t0);

        // A drag: the position keeps changing, nothing is reported.
        let mut now = t0;
        for step in 1..=4 {
            now += Duration::from_millis(100);
            let at = Pos2::new(400.0 + 50.0 * step as f32, 300.0);
            let (reported, _) = frame(&ctx, &mut tracker, Some(at), now);
            assert_eq!(reported, None, "still moving");
            assert!(tracker.is_pending());
        }

        // It stops. Not yet settled, then settled.
        let rest = Pos2::new(600.0, 300.0);
        now += Duration::from_millis(100);
        assert_eq!(frame(&ctx, &mut tracker, Some(rest), now).0, None);
        now += SETTLE_AFTER;
        let (reported, _) = frame(&ctx, &mut tracker, Some(rest), now);
        assert_eq!(reported, saved(600.0, 300.0));
        assert!(!tracker.is_pending());

        // And never again for the same spot.
        now += Duration::from_secs(5);
        assert_eq!(frame(&ctx, &mut tracker, Some(rest), now).0, None);
        assert_eq!(tracker.flush(), None);
    }

    #[test]
    fn moving_back_to_the_known_position_reports_nothing() {
        let ctx = Context::default();
        let mut tracker = PositionTracker::with_screens(saved(400.0, 300.0), one_screen);
        let t0 = Instant::now();
        frame(&ctx, &mut tracker, Some(Pos2::new(400.0, 300.0)), t0);
        frame(
            &ctx,
            &mut tracker,
            Some(Pos2::new(500.0, 300.0)),
            t0 + Duration::from_millis(50),
        );
        frame(
            &ctx,
            &mut tracker,
            Some(Pos2::new(400.0, 300.0)),
            t0 + Duration::from_millis(100),
        );
        let (reported, _) = frame(
            &ctx,
            &mut tracker,
            Some(Pos2::new(400.0, 300.0)),
            t0 + Duration::from_millis(100) + SETTLE_AFTER,
        );
        assert_eq!(reported, None);
    }

    #[test]
    fn closing_mid_move_hands_over_the_last_position() {
        let ctx = Context::default();
        let mut tracker = PositionTracker::with_screens(saved(400.0, 300.0), one_screen);
        let t0 = Instant::now();
        frame(&ctx, &mut tracker, Some(Pos2::new(400.0, 300.0)), t0);
        frame(
            &ctx,
            &mut tracker,
            Some(Pos2::new(900.0, 350.0)),
            t0 + Duration::from_millis(100),
        );
        assert_eq!(tracker.flush(), saved(900.0, 350.0));
        assert_eq!(tracker.flush(), None, "handed over only once");
    }

    #[test]
    fn a_saved_position_off_every_screen_is_pulled_back_and_saved() {
        let ctx = Context::default();
        let mut tracker = PositionTracker::with_screens(saved(5000.0, 300.0), one_screen);
        let t0 = Instant::now();
        let (reported, commands) = frame(&ctx, &mut tracker, Some(Pos2::new(5000.0, 300.0)), t0);
        assert_eq!(reported, None);
        let target = Pos2::new(1920.0 - WINDOW_SIZE.x, 300.0);
        assert!(commands.contains(&ViewportCommand::OuterPosition(target)));

        // The window then shows up at the corrected spot and that is saved.
        let (reported, _) = frame(
            &ctx,
            &mut tracker,
            Some(target),
            t0 + Duration::from_millis(50),
        );
        assert_eq!(reported, None);
        let (reported, _) = frame(
            &ctx,
            &mut tracker,
            Some(target),
            t0 + Duration::from_millis(50) + SETTLE_AFTER,
        );
        assert_eq!(reported, saved(target.x, target.y));
    }

    #[test]
    fn a_fresh_window_goes_to_the_default_corner_and_is_saved() {
        let ctx = Context::default();
        let mut tracker = PositionTracker::with_screens(None, one_screen);
        let t0 = Instant::now();
        let (_, commands) = frame(&ctx, &mut tracker, Some(Pos2::new(100.0, 100.0)), t0);
        let corner = default_position(&one_screen(1.0), MONITOR, WINDOW_SIZE);
        assert!(commands.contains(&ViewportCommand::OuterPosition(corner)));
        let (reported, _) = frame(&ctx, &mut tracker, Some(corner), t0 + SETTLE_AFTER * 2);
        assert_eq!(reported, saved(corner.x, corner.y));
    }

    #[test]
    fn a_window_whose_position_is_not_known_yet_is_left_alone() {
        let ctx = Context::default();
        let mut tracker = PositionTracker::with_screens(saved(400.0, 300.0), one_screen);
        let (reported, commands) = frame(&ctx, &mut tracker, None, Instant::now());
        assert_eq!(reported, None);
        assert!(commands.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_wayland_is_opt_in() {
        use std::ffi::OsStr;
        assert!(!wants_native_wayland(None));
        assert!(!wants_native_wayland(Some(OsStr::new(""))));
        assert!(!wants_native_wayland(Some(OsStr::new("0"))));
        assert!(wants_native_wayland(Some(OsStr::new("1"))));
        assert!(wants_native_wayland(Some(OsStr::new("true"))));
    }
}
