//! F0 platform spike (throwaway, never moved into product code).
//!
//! Proves that eframe can carry: transparent + borderless + always-on-top +
//! draggable window, a tray icon with Show/Hide/Quit, and an OS idle-time read
//! (ADR-003: ask the OS only, no global input hooks).
//!
//! Usage:
//!   cargo run --release --manifest-path spikes/platform-spike/Cargo.toml -- [flags]
//! Flags:
//!   --measure <secs>   log CPU/RSS, print a summary after <secs> and exit
//!   --start-hidden     start with the window hidden (tray left-click shows it)
//!   --wayland          Linux only: native Wayland backend (default is X11, ADR-002)

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, PointerButton, Pos2, Rect, Sense, Vec2, ViewportCommand};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const WINDOW_SIZE: [f32; 2] = [180.0, 210.0];
const TICK: Duration = Duration::from_secs(1);
/// Seconds ignored at startup before the CPU baseline is taken.
const SETTLE: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Idle time (OS query only)
// ---------------------------------------------------------------------------

mod idle {
    /// Seconds since the last user input, as reported by the OS.
    pub struct IdleProbe {
        #[cfg(target_os = "linux")]
        conn: Option<(x11rb::rust_connection::RustConnection, u32)>,
    }

    #[cfg(windows)]
    impl IdleProbe {
        pub fn new() -> Self {
            Self {}
        }

        pub fn source(&self) -> &'static str {
            "win32 GetLastInputInfo"
        }

        pub fn read(&mut self) -> Result<f64, String> {
            use windows_sys::Win32::System::SystemInformation::GetTickCount;
            use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
            let mut info = LASTINPUTINFO {
                cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
                dwTime: 0,
            };
            // SAFETY: `info` is a valid, correctly sized LASTINPUTINFO.
            if unsafe { GetLastInputInfo(&mut info) } == 0 {
                return Err("GetLastInputInfo failed".into());
            }
            // SAFETY: no arguments, no preconditions.
            let now = unsafe { GetTickCount() };
            Ok(f64::from(now.wrapping_sub(info.dwTime)) / 1000.0)
        }
    }

    #[cfg(target_os = "macos")]
    impl IdleProbe {
        pub fn new() -> Self {
            Self {}
        }

        pub fn source(&self) -> &'static str {
            "macos CGEventSourceSecondsSinceLastEventType"
        }

        pub fn read(&mut self) -> Result<f64, String> {
            #[link(name = "ApplicationServices", kind = "framework")]
            extern "C" {
                fn CGEventSourceSecondsSinceLastEventType(state_id: i32, event_type: u32) -> f64;
            }
            const COMBINED_SESSION_STATE: i32 = 0; // kCGEventSourceStateCombinedSessionState
            const ANY_INPUT_EVENT_TYPE: u32 = u32::MAX; // kCGAnyInputEventType (~0)
            // SAFETY: plain C function taking two integers, returns a double.
            let secs = unsafe {
                CGEventSourceSecondsSinceLastEventType(COMBINED_SESSION_STATE, ANY_INPUT_EVENT_TYPE)
            };
            if secs.is_finite() && secs >= 0.0 {
                Ok(secs)
            } else {
                Err(format!("unexpected value {secs}"))
            }
        }
    }

    #[cfg(target_os = "linux")]
    impl IdleProbe {
        pub fn new() -> Self {
            use x11rb::connection::Connection;
            let conn = x11rb::connect(None).ok().map(|(c, screen)| {
                let root = c.setup().roots[screen].root;
                (c, root)
            });
            Self { conn }
        }

        pub fn source(&self) -> &'static str {
            "x11 XScreenSaver QueryInfo"
        }

        pub fn read(&mut self) -> Result<f64, String> {
            use x11rb::protocol::screensaver::ConnectionExt as _;
            let (conn, root) = self
                .conn
                .as_ref()
                .ok_or_else(|| "no X11 connection (DISPLAY unset?)".to_string())?;
            let reply = conn
                .screensaver_query_info(*root)
                .map_err(|e| e.to_string())?
                .reply()
                .map_err(|e| e.to_string())?;
            Ok(f64::from(reply.ms_since_user_input) / 1000.0)
        }
    }
}

// ---------------------------------------------------------------------------
// Own-process CPU time and resident memory
// ---------------------------------------------------------------------------

mod procstats {
    /// Total (user + kernel) CPU time of this process, in seconds.
    #[cfg(windows)]
    pub fn cpu_seconds() -> f64 {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
        // SAFETY: all out-pointers are valid FILETIMEs; pseudo handle is always valid.
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        if ok == 0 {
            return 0.0;
        }
        let to_u64 = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
        (to_u64(k) + to_u64(u)) as f64 / 10_000_000.0 // 100 ns units
    }

    /// Working set (the Windows analogue of RSS), bytes.
    #[cfg(windows)]
    pub fn rss_bytes() -> u64 {
        use windows_sys::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // SAFETY: zeroed POD struct, `cb` set to its size, valid pseudo handle.
        unsafe {
            let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) == 0 {
                return 0;
            }
            pmc.WorkingSetSize as u64
        }
    }

    #[cfg(unix)]
    pub fn cpu_seconds() -> f64 {
        // SAFETY: zeroed rusage is valid; getrusage fills it.
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) } != 0 {
            return 0.0;
        }
        let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1_000_000.0;
        tv(ru.ru_utime) + tv(ru.ru_stime)
    }

    #[cfg(target_os = "linux")]
    pub fn rss_bytes() -> u64 {
        // /proc/self/statm: size resident shared ... (in pages)
        let pages: u64 = std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|s| s.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
            .unwrap_or(0);
        // SAFETY: sysconf with a valid name has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        pages * (page.max(0) as u64)
    }

    #[cfg(target_os = "macos")]
    pub fn rss_bytes() -> u64 {
        // `ps` avoids a mach FFI surface in a throwaway spike. Output is in KiB.
        std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map_or(0, |kib| kib * 1024)
    }
}

// ---------------------------------------------------------------------------
// Tray
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum TrayCmd {
    Show,
    Hide,
    Toggle,
    Quit,
}

/// 32x32 RGBA disc, generated in code so the spike needs no asset files.
fn tray_icon_image() -> Icon {
    const N: u32 = 32;
    let mut rgba = Vec::with_capacity((N * N * 4) as usize);
    let c = (N as f32 - 1.0) / 2.0;
    for y in 0..N {
        for x in 0..N {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            let a = (13.0 - d).clamp(0.0, 1.0); // 1px soft edge, radius ~13
            rgba.extend_from_slice(&[255, 140, 60, (a * 255.0) as u8]);
        }
    }
    Icon::from_rgba(rgba, N, N).expect("valid 32x32 RGBA buffer")
}

struct TrayHandle {
    /// Kept alive: dropping the TrayIcon removes it from the tray.
    _icon: TrayIcon,
    rx: Receiver<TrayCmd>,
}

fn build_tray(ctx: &egui::Context) -> Result<TrayHandle, String> {
    let show = MenuItem::new("Show", true, None);
    let hide = MenuItem::new("Hide", true, None);
    let quit = MenuItem::new("Quit", true, None);
    let menu = Menu::new();
    menu.append_items(&[&show, &hide, &PredefinedMenuItem::separator(), &quit])
        .map_err(|e| e.to_string())?;

    let (tx, rx): (Sender<TrayCmd>, Receiver<TrayCmd>) = mpsc::channel();

    // Handlers run on the thread that pumps the tray's messages; forward to the
    // UI via a channel and wake the (possibly hidden) app with request_repaint.
    {
        let (tx, ctx) = (tx.clone(), ctx.clone());
        let ids: [(MenuId, TrayCmd); 3] = [
            (show.id().clone(), TrayCmd::Show),
            (hide.id().clone(), TrayCmd::Hide),
            (quit.id().clone(), TrayCmd::Quit),
        ];
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |ev: MenuEvent| {
            if let Some((_, cmd)) = ids.iter().find(|(id, _)| *id == ev.id) {
                let _ = tx.send(*cmd);
                ctx.request_repaint();
            }
        })));
    }
    {
        let ctx = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = ev
            {
                let _ = tx.send(TrayCmd::Toggle);
                ctx.request_repaint();
            }
        }));
    }

    let icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("platform-spike (left click: toggle)")
        .with_icon(tray_icon_image())
        .build()
        .map_err(|e| e.to_string())?;
    Ok(TrayHandle { _icon: icon, rx })
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

struct Spike {
    tray: Option<TrayHandle>,
    tray_error: Option<String>,
    probe: idle::IdleProbe,
    idle_secs: Result<f64, String>,
    visible: bool,
    started: Instant,
    last_tick: Instant,
    ticks: u64,
    drags: u32,
    measure: Option<Duration>,
    baseline: Option<(Instant, f64)>,
    peak_rss: u64,
}

impl Spike {
    fn new(cc: &eframe::CreationContext<'_>, measure: Option<Duration>, start_hidden: bool) -> Self {
        let (tray, tray_error) = match build_tray(&cc.egui_ctx) {
            Ok(t) => (Some(t), None),
            Err(e) => {
                eprintln!("tray: FAILED to create: {e}");
                (None, Some(e))
            }
        };
        let mut probe = idle::IdleProbe::new();
        let idle_secs = probe.read();
        println!("idle source: {}", probe.source());
        println!("tray: {}", if tray.is_some() { "created" } else { "unavailable" });
        Self {
            tray,
            tray_error,
            probe,
            idle_secs,
            visible: !start_hidden,
            started: Instant::now(),
            last_tick: Instant::now(),
            ticks: 0,
            drags: 0,
            measure,
            baseline: None,
            peak_rss: 0,
        }
    }

    fn drain_tray(&mut self, ctx: &egui::Context) {
        let cmds: Vec<TrayCmd> = match &self.tray {
            Some(tray) => tray.rx.try_iter().collect(),
            None => return,
        };
        for cmd in cmds {
            println!("tray cmd: {cmd:?} (visible was {})", self.visible);
            match cmd {
                TrayCmd::Show => self.set_visible(ctx, true),
                TrayCmd::Hide => self.set_visible(ctx, false),
                TrayCmd::Toggle => self.set_visible(ctx, !self.visible),
                TrayCmd::Quit => ctx.send_viewport_cmd(ViewportCommand::Close),
            }
        }
    }

    fn set_visible(&mut self, ctx: &egui::Context, visible: bool) {
        self.visible = visible;
        ctx.send_viewport_cmd(ViewportCommand::Visible(visible));
    }

    fn tick(&mut self, ctx: &egui::Context) {
        self.last_tick = Instant::now();
        self.ticks += 1;
        self.idle_secs = self.probe.read();
        let rss = procstats::rss_bytes();
        self.peak_rss = self.peak_rss.max(rss);

        if self.baseline.is_none() && self.started.elapsed() >= SETTLE {
            self.baseline = Some((Instant::now(), procstats::cpu_seconds()));
        }

        if self.ticks.is_multiple_of(5) {
            let cpu = self.window_cpu_percent();
            println!(
                "t={:>4}s visible={} idle={} cpu={} rss={:.1}MB drags={}",
                self.started.elapsed().as_secs(),
                self.visible,
                match &self.idle_secs {
                    Ok(s) => format!("{s:.1}s"),
                    Err(e) => format!("ERR({e})"),
                },
                cpu.map_or("n/a".to_string(), |c| format!("{c:.2}%")),
                rss as f64 / 1_048_576.0,
                self.drags,
            );
        }

        if let Some(limit) = self.measure {
            if self.started.elapsed() >= limit {
                let cpu = self.window_cpu_percent().unwrap_or(f64::NAN);
                println!(
                    "SUMMARY visible_at_end={} cpu_avg_pct={cpu:.3} rss_end_mb={:.1} rss_peak_mb={:.1} window_s={:.0}",
                    self.visible,
                    rss as f64 / 1_048_576.0,
                    self.peak_rss as f64 / 1_048_576.0,
                    self.baseline.map_or(0.0, |(t, _)| t.elapsed().as_secs_f64()),
                );
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
        }
    }

    /// Average CPU of this process (percent of one core) since the baseline.
    fn window_cpu_percent(&self) -> Option<f64> {
        let (t0, cpu0) = self.baseline?;
        let wall = t0.elapsed().as_secs_f64();
        (wall > 0.5).then(|| (procstats::cpu_seconds() - cpu0) / wall * 100.0)
    }
}

impl eframe::App for Spike {
    /// Runs every frame and, while hidden, whenever a repaint is requested —
    /// which is why tray commands and sampling live here and not in `ui`.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_tray(ctx);
        if self.last_tick.elapsed() >= TICK {
            self.tick(ctx);
        }
        ctx.request_repaint_after(TICK);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0] // fully transparent window background
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::no_frame().show(ui, |ui| {
            let area = ui.max_rect();
            let center = Pos2::new(area.center().x, area.top() + 85.0);
            let radius = 65.0;

            // Whole window is the drag handle; the OS moves the window.
            let resp = ui.interact(area, ui.make_persistent_id("drag-handle"), Sense::click_and_drag());
            if resp.drag_started_by(PointerButton::Primary) {
                self.drags += 1;
                println!("drag started (#{})", self.drags);
                ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
            }

            let p = ui.painter();
            p.circle_filled(center, radius, Color32::from_rgb(255, 140, 60));
            p.circle_stroke(center, radius, egui::Stroke::new(3.0, Color32::from_rgb(120, 50, 10)));
            for dx in [-22.0, 22.0] {
                p.circle_filled(center + Vec2::new(dx, -10.0), 8.0, Color32::from_rgb(30, 20, 10));
            }

            let label = Rect::from_center_size(
                Pos2::new(area.center().x, area.bottom() - 28.0),
                Vec2::new(area.width() - 12.0, 40.0),
            );
            p.rect_filled(label, 8.0, Color32::from_black_alpha(190));
            let idle_text = match &self.idle_secs {
                Ok(s) => format!("idle {s:.0}s"),
                Err(_) => "idle n/a".to_string(),
            };
            let tray_text = if self.tray.is_some() { "tray ok" } else { "tray FAILED" };
            p.text(
                label.center(),
                egui::Align2::CENTER_CENTER,
                format!("{idle_text} | {tray_text}"),
                egui::FontId::proportional(14.0),
                Color32::WHITE,
            );
            if let Some(e) = &self.tray_error {
                p.text(
                    Pos2::new(area.center().x, area.bottom() - 6.0),
                    egui::Align2::CENTER_BOTTOM,
                    e.chars().take(28).collect::<String>(),
                    egui::FontId::proportional(10.0),
                    Color32::LIGHT_RED,
                );
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    let measure = args
        .iter()
        .position(|a| a == "--measure")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_secs);
    if let Some(m) = measure {
        // The CPU baseline starts after SETTLE; a shorter run would print NaN.
        if m <= SETTLE + Duration::from_secs(1) {
            eprintln!("--measure must be greater than {} seconds", SETTLE.as_secs() + 1);
            std::process::exit(2);
        }
    }
    let start_hidden = args.iter().any(|a| a == "--start-hidden");
    #[cfg(target_os = "linux")]
    let native_wayland = args.iter().any(|a| a == "--wayland");

    let viewport = egui::ViewportBuilder::default()
        .with_title("platform-spike")
        .with_inner_size(WINDOW_SIZE)
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_always_on_top()
        .with_taskbar(false)
        .with_visible(!start_hidden);

    #[allow(unused_mut)]
    let mut options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    // ADR-002: on Linux default to X11 (XWayland in a Wayland session).
    #[cfg(target_os = "linux")]
    {
        options.event_loop_builder = Some(Box::new(move |builder| {
            use winit::platform::{wayland::EventLoopBuilderExtWayland, x11::EventLoopBuilderExtX11};
            if native_wayland {
                builder.with_wayland();
            } else {
                builder.with_x11();
            }
        }));
    }

    eframe::run_native(
        "platform-spike",
        options,
        Box::new(move |cc| Ok(Box::new(Spike::new(cc, measure, start_hidden)))),
    )
}
