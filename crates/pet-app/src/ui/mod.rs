//! The desktop pet's window, tray and game UI.
//!
//! The UI never owns game state. Every frame it reads the engine's latest
//! [`Snapshot`] and draws it; every user action becomes a [`Command`] sent to
//! the engine, whose answer comes back in the next snapshot. The one thing the
//! UI decides for itself is whether the window is shown.
//!
//! # Frame rate
//!
//! The pet breathes, so something is always moving, but a desktop widget must
//! cost next to nothing while nobody looks at it. While idle the UI repaints
//! at [`CALM_FRAME`]; for a moment after any input, and while a reaction plays,
//! at [`ACTIVE_FRAME`]. A hidden window repaints only when the tray (or an
//! exit timer) wakes it.

mod character;
mod hud;
mod menu;
mod tray;
mod window;

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, Key, PointerButton, Pos2, Rect, Sense, Stroke, StrokeKind, UiBuilder, Vec2,
    ViewportCommand, Visuals,
};
use pet_core::Rules;

use crate::autostart::{Autostart, AutostartError};
use crate::engine::{ActionRecord, Command, Runtime, Snapshot, StorageStatus};
use crate::store::LoadSource;
use character::{Expression, Look, REACTION_SECONDS, Reaction};
use hud::{ToastKind, Warning, is_game_locked};
use menu::{AutostartItem, Choice, MenuModel, Request};
use tray::{Tray, TrayCommand};
use window::PositionTracker;

/// Repaint interval while something is being animated or touched.
const ACTIVE_FRAME: Duration = Duration::from_millis(33);
/// Repaint interval while idle: two frames a second is enough for a slow breath
/// and keeps the process under 1 % of a core (measured: a frame costs about
/// 3 ms on Windows, the rest of the app about 0.1 %).
const CALM_FRAME: Duration = Duration::from_millis(500);
/// How long the fast frame rate lasts after the last input.
const ACTIVE_AFTER_INPUT: Duration = Duration::from_millis(1500);

/// How long a toast stays.
const TOAST_SECONDS: f32 = 3.5;
/// A start-up notice (recovered save file) stays longer.
const NOTICE_SECONDS: f32 = 8.0;

/// Top part of the window: the pet and its toast.
const STAGE_HEIGHT: f32 = 176.0;
/// Gap between the window edge and the HUD card.
const CARD_MARGIN: f32 = 8.0;

/// Colours. The app has no design system yet; these are its first tokens and
/// every colour used by the UI comes from here.
pub(crate) mod theme {
    use eframe::egui::Color32;

    pub const BODY: Color32 = Color32::from_rgb(255, 176, 104);
    pub const BODY_SHADE: Color32 = Color32::from_rgb(176, 94, 46);
    pub const BODY_SAD: Color32 = Color32::from_rgb(150, 170, 200);
    pub const BODY_SAD_SHADE: Color32 = Color32::from_rgb(84, 100, 132);
    pub const BELLY: Color32 = Color32::from_rgb(255, 220, 176);
    pub const INNER_EAR: Color32 = Color32::from_rgb(255, 150, 150);
    pub const CHEEK: Color32 = Color32::from_rgb(255, 128, 128);
    pub const INK: Color32 = Color32::from_rgb(52, 34, 28);
    pub const TEAR: Color32 = Color32::from_rgb(120, 190, 255);
    pub const SPARKLE: Color32 = Color32::from_rgb(255, 232, 120);
    pub const ZZZ: Color32 = Color32::from_rgb(226, 232, 255);

    pub const CARD: Color32 = Color32::from_rgba_premultiplied(22, 25, 36, 230);
    pub const CARD_EDGE: Color32 = Color32::from_rgb(70, 76, 96);
    pub const TRACK: Color32 = Color32::from_rgb(44, 49, 66);
    pub const TEXT: Color32 = Color32::from_rgb(240, 242, 248);
    pub const TEXT_DIM: Color32 = Color32::from_rgb(178, 184, 202);
    pub const POINTS: Color32 = Color32::from_rgb(255, 214, 102);
    pub const XP: Color32 = Color32::from_rgb(132, 150, 255);
    pub const GOOD: Color32 = Color32::from_rgb(96, 208, 130);
    pub const WARN: Color32 = Color32::from_rgb(255, 190, 80);
    pub const BAD: Color32 = Color32::from_rgb(255, 120, 112);
    pub const FOCUS: Color32 = Color32::from_rgb(120, 180, 255);
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Developer and test switches of the windowed run.
#[derive(Debug, Clone, Default)]
pub struct UiOptions {
    /// Quit by itself after this long (the app saves on the way out).
    pub exit_after: Option<Duration>,
    /// Start with the window hidden; the tray shows it.
    pub start_hidden: bool,
    /// Write one frame to this file (binary PPM, transparency flattened onto
    /// grey) shortly after start-up and quit.
    pub screenshot: Option<PathBuf>,
    /// Open the menu before the screenshot is taken.
    pub screenshot_menu: bool,
}

/// The window could not be created or its event loop failed.
#[derive(Debug)]
pub struct UiError(String);

impl fmt::Display for UiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot run the window: {}", self.0)
    }
}

impl std::error::Error for UiError {}

/// Runs the window until the user quits. Takes the running game with it and
/// stops it (saving) on the way out.
pub fn run(runtime: Runtime, rules: Rules, options: UiOptions) -> Result<(), UiError> {
    let saved = runtime.snapshot().window_position;
    let native = window::native_options(window::viewport(saved, options.start_hidden));
    eframe::run_native(
        "VirtualGame",
        native,
        Box::new(move |cc| Ok(Box::new(PetApp::new(cc, runtime, rules, options, saved)))),
    )
    .map_err(|err| UiError(err.to_string()))
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Toast {
    text: String,
    kind: ToastKind,
    until: Instant,
}

struct PetApp {
    /// `None` once it has been shut down in `on_exit`.
    runtime: Option<Runtime>,
    rules: Rules,
    options: UiOptions,
    started: Instant,

    snapshot: Arc<Snapshot>,
    engine_stopped: bool,

    tray: Option<Tray>,
    position: PositionTracker,
    visible: bool,

    seen_action_seq: u64,
    reaction: Option<(Reaction, Instant)>,
    sparkles: Option<Instant>,
    toast: Option<Toast>,

    /// Frames stay fast until this moment.
    active_until: Instant,
    /// Where the menu opens (the last secondary click or the pet's centre).
    menu_anchor: Pos2,
    /// A menu opening requested by something other than the pointer.
    menu_open_requested: bool,

    /// The login-start entry; `None` when this system has no usable one.
    autostart: Option<Autostart>,
    /// What the entry looked like the last time it was read (when the menu
    /// opened or after a change); `None` when it could not be read.
    autostart_enabled: Option<bool>,
    /// The app runs from a macOS App Translocation copy (see
    /// [`AutostartError::Translocated`]).
    autostart_needs_install: bool,

    shot_requested: bool,
    shot_done: Arc<AtomicBool>,
}

impl PetApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        runtime: Runtime,
        rules: Rules,
        options: UiOptions,
        saved: Option<crate::store::WindowPosition>,
    ) -> Self {
        apply_visuals(&cc.egui_ctx);
        let tray = match Tray::new(&cc.egui_ctx) {
            Ok(tray) => Some(tray),
            Err(err) => {
                eprintln!("virtualgame: the tray icon is unavailable: {err}");
                None
            }
        };

        let snapshot = runtime.snapshot();
        let now = Instant::now();
        let toast = storage_notice(&snapshot.storage).map(|(text, kind)| Toast {
            text,
            kind,
            until: now + Duration::from_secs_f32(NOTICE_SECONDS),
        });
        let seen_action_seq = snapshot.last_action.map_or(0, |record| record.seq);
        let visible = !options.start_hidden;
        let mut autostart_needs_install = false;
        let autostart = match Autostart::system() {
            Ok(autostart) => Some(autostart),
            Err(err) => {
                autostart_needs_install = matches!(err, AutostartError::Translocated(_));
                eprintln!("virtualgame: {err}");
                None
            }
        };

        let mut app = Self {
            runtime: Some(runtime),
            rules,
            options,
            started: now,
            snapshot,
            engine_stopped: false,
            tray,
            position: PositionTracker::new(saved),
            visible,
            seen_action_seq,
            reaction: None,
            sparkles: None,
            toast,
            active_until: now + ACTIVE_AFTER_INPUT,
            menu_anchor: Pos2::new(window::WINDOW_SIZE.x / 2.0, STAGE_HEIGHT / 2.0),
            menu_open_requested: false,
            autostart,
            autostart_enabled: None,
            autostart_needs_install,
            shot_requested: false,
            shot_done: Arc::new(AtomicBool::new(false)),
        };
        app.refresh_autostart();
        app
    }

    // -- commands to the engine and the window ------------------------------

    fn send(&mut self, command: Command) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        if runtime.engine().send(command).is_err() {
            self.engine_stopped = true;
        }
    }

    /// Sends `command`, then asks the engine to write the result to disk.
    fn send_and_save(&mut self, command: Command) {
        self.send(command);
        self.send(Command::SaveNow);
    }

    fn set_visible(&mut self, ctx: &egui::Context, visible: bool) {
        self.visible = visible;
        ctx.send_viewport_cmd(ViewportCommand::Visible(visible));
        if visible {
            ctx.send_viewport_cmd(ViewportCommand::Focus);
            self.active_until = Instant::now() + ACTIVE_AFTER_INPUT;
        }
    }

    fn quit(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn can_hide(&self) -> bool {
        self.tray.is_some()
    }

    // -- login start ----------------------------------------------------------

    /// Re-reads the login entry; the user may have changed it in the system's
    /// own settings since the last look.
    fn refresh_autostart(&mut self) {
        self.autostart_enabled =
            self.autostart
                .as_ref()
                .and_then(|autostart| match autostart.is_enabled() {
                    Ok(enabled) => Some(enabled),
                    Err(err) => {
                        eprintln!("virtualgame: {err}");
                        None
                    }
                });
    }

    fn autostart_item(&self) -> AutostartItem {
        if self.autostart_needs_install {
            return AutostartItem::NeedsInstall;
        }
        match self.autostart_enabled {
            None => AutostartItem::Unavailable,
            Some(true) => AutostartItem::On,
            Some(false) => AutostartItem::Off,
        }
    }

    /// Applies the state the check box now shows.
    fn set_autostart(&mut self, enabled: bool, now: Instant) {
        let Some(autostart) = self.autostart.as_mut() else {
            return;
        };
        match autostart.set_enabled(enabled) {
            Ok(()) => {
                self.autostart_enabled = Some(enabled);
                let text = if enabled {
                    "Açılışta başlatma açıldı"
                } else {
                    "Açılışta başlatma kapatıldı"
                };
                self.set_toast(text.to_owned(), ToastKind::Info, now);
            }
            Err(err) => {
                eprintln!("virtualgame: {err}");
                self.refresh_autostart();
                self.set_toast(
                    "Açılışta başlatma değiştirilemedi".to_owned(),
                    ToastKind::Bad,
                    now,
                );
            }
        }
    }

    // -- per-frame bookkeeping ----------------------------------------------

    /// Reads the engine's newest snapshot and reacts to what changed.
    fn refresh_snapshot(&mut self, now: Instant) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let snapshot = runtime.snapshot();
        if snapshot.revision != self.snapshot.revision {
            self.snapshot = snapshot;
        }
        if let Some(record) = self.snapshot.last_action
            && record.seq > self.seen_action_seq
        {
            self.seen_action_seq = record.seq;
            self.on_action(record, now);
        }
    }

    fn on_action(&mut self, record: ActionRecord, now: Instant) {
        use crate::engine::CareAction;
        match record.result {
            Ok(outcome) => {
                self.reaction = Some((Reaction::of_care(record.action), now));
                if outcome.leveled_up {
                    self.sparkles = Some(now);
                    self.set_toast(
                        format!("Seviye atladı: {}!", outcome.level),
                        ToastKind::Good,
                        now,
                    );
                } else {
                    let text = match record.action {
                        CareAction::Feed => "Afiyet olsun!",
                        CareAction::Play => "Çok eğlenceli!",
                        CareAction::Rest => "Dinlendi.",
                    };
                    self.set_toast(text.to_owned(), ToastKind::Info, now);
                }
            }
            Err(pet_core::ActionError::InsufficientPoints {
                required,
                available,
            }) => {
                self.reaction = Some((Reaction::Refuse, now));
                self.set_toast(
                    format!("Yetersiz puan: {required} gerekli, {available} var"),
                    ToastKind::Bad,
                    now,
                );
            }
        }
        self.active_until = self.active_until.max(now + ACTIVE_AFTER_INPUT);
    }

    fn set_toast(&mut self, text: String, kind: ToastKind, now: Instant) {
        self.toast = Some(Toast {
            text,
            kind,
            until: now + Duration::from_secs_f32(TOAST_SECONDS),
        });
    }

    fn expire_animations(&mut self, now: Instant) {
        let reaction_length = Duration::from_secs_f32(REACTION_SECONDS);
        if self
            .reaction
            .is_some_and(|(_, since)| now.duration_since(since) >= reaction_length)
        {
            self.reaction = None;
        }
        if self
            .sparkles
            .is_some_and(|since| now.duration_since(since) >= reaction_length * 2)
        {
            self.sparkles = None;
        }
        if self.toast.as_ref().is_some_and(|toast| now >= toast.until) {
            self.toast = None;
        }
    }

    fn drain_tray(&mut self, ctx: &egui::Context) {
        let commands = self.tray.as_ref().map(Tray::drain).unwrap_or_default();
        for command in commands {
            match command {
                TrayCommand::Toggle => self.set_visible(ctx, !self.visible),
                TrayCommand::Quit => self.quit(ctx),
            }
        }
    }

    fn track_input(&mut self, ctx: &egui::Context, now: Instant) {
        let touched =
            ctx.input(|input| !input.events.is_empty() || input.pointer.delta() != Vec2::ZERO);
        if touched {
            self.active_until = now + ACTIVE_AFTER_INPUT;
        }
    }

    fn track_position(&mut self, ctx: &egui::Context, now: Instant) {
        if !self.visible {
            return;
        }
        if let Some(position) = self.position.update(ctx, now) {
            self.send(Command::SetWindowPosition(position));
            // A settled move is saved at once, not at the next debounce.
            self.send(Command::SaveNow);
        }
    }

    /// Developer switches: the exit timer and the one-shot screenshot.
    fn run_dev_options(&mut self, ctx: &egui::Context, now: Instant) {
        let elapsed = now.duration_since(self.started);
        if let Some(limit) = self.options.exit_after
            && elapsed >= limit
        {
            self.quit(ctx);
        }
        if let Some(path) = self.options.screenshot.clone() {
            if self.options.screenshot_menu
                && !self.menu_open_requested
                && elapsed >= Duration::from_millis(600)
                && !self.shot_requested
            {
                self.menu_open_requested = true;
            }
            let ready = elapsed >= Duration::from_millis(1500);
            if ready && !self.shot_requested {
                self.shot_requested = true;
                let done = Arc::clone(&self.shot_done);
                ctx.request_screenshot(move |image| {
                    if let Err(err) = write_ppm(&path, &image) {
                        eprintln!("virtualgame: cannot write the screenshot: {err}");
                    }
                    done.store(true, Ordering::SeqCst);
                });
            }
            if self.shot_done.load(Ordering::SeqCst) {
                self.quit(ctx);
            }
        }
    }

    /// When the next frame is due, if one is needed at all.
    fn next_frame_in(&self, now: Instant) -> Option<Duration> {
        let mut next: Option<Duration> = None;
        let mut want = |duration: Duration| {
            next = Some(next.map_or(duration, |current| current.min(duration)));
        };
        if self.visible {
            let animating = self.reaction.is_some()
                || self.sparkles.is_some()
                || now < self.active_until
                || self.position.is_pending();
            want(if animating { ACTIVE_FRAME } else { CALM_FRAME });
        }
        // Hidden: no frames of our own; the tray (or a timer) wakes the app.
        if let Some(limit) = self.options.exit_after {
            want(limit.saturating_sub(now.duration_since(self.started)));
        }
        if self.options.screenshot.is_some() {
            want(Duration::from_millis(100));
        }
        next
    }
}

impl eframe::App for PetApp {
    /// Runs before every frame and, unlike `ui`, also while the window is
    /// hidden; so tray commands and bookkeeping live here.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let now = Instant::now();
        self.drain_tray(ctx);
        self.refresh_snapshot(now);
        self.expire_animations(now);
        self.track_input(ctx, now);
        self.track_position(ctx, now);
        self.run_dev_options(ctx, now);
        if let Some(wait) = self.next_frame_in(now) {
            ctx.request_repaint_after(wait);
        }
    }

    /// The window background is fully transparent.
    fn clear_color(&self, _visuals: &Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        egui::CentralPanel::no_frame().show(ui, |ui| {
            let area = ui.max_rect();
            let stage = Rect::from_min_size(area.min, Vec2::new(area.width(), STAGE_HEIGHT));

            // The whole window is one widget: drag to move, right click or
            // Enter / Space (when focused) for the menu.
            let response = ui.interact(area, ui.make_persistent_id("pet"), Sense::click_and_drag());
            // Labels for assistive technology: inert while egui's `accesskit`
            // feature is off, kept so that switching it on needs no UI change.
            // Keyboard use (Tab to focus, Enter / Space for the menu) works
            // either way.
            let locked = is_game_locked(&self.snapshot);
            let mood = face(&self.snapshot, self.rules.need_max).describe();
            response.widget_info(|| {
                let label = if locked {
                    format!(
                        "Evcil hayvan. {} {} Menüyü açmak için sağ tıklayın ya da Enter'a basın",
                        hud::LOCKED_TITLE,
                        hud::LOCKED_REASON
                    )
                } else {
                    format!(
                        "Evcil hayvan, {}. Menüyü açmak için sağ tıklayın ya da Enter'a basın",
                        mood.to_lowercase()
                    )
                };
                egui::WidgetInfo::labeled(egui::Role::Button, true, label)
            });
            if response.drag_started_by(PointerButton::Primary) {
                ctx.send_viewport_cmd(ViewportCommand::StartDrag);
            }

            let mut request = Request::Keep;
            if response.secondary_clicked() {
                if let Some(at) = response.interact_pointer_pos() {
                    self.menu_anchor = at;
                }
                request = Request::Open;
            } else {
                let from_keyboard = response.has_focus()
                    && ctx.input(|i| i.key_pressed(Key::Enter) || i.key_pressed(Key::Space));
                let requested = std::mem::take(&mut self.menu_open_requested);
                if from_keyboard || requested {
                    self.menu_anchor = stage.center();
                    request = Request::Open;
                }
            }

            self.paint(ui, area, stage);

            if response.has_focus() {
                ui.painter().rect_stroke(
                    area.shrink(1.0),
                    14.0,
                    Stroke::new(2.0, theme::FOCUS),
                    StrokeKind::Inside,
                );
            }

            if request == Request::Open {
                self.refresh_autostart();
            }
            let model = MenuModel {
                points: self.snapshot.points,
                feed_cost: self.rules.feed.cost_points,
                play_cost: self.rules.play.cost_points,
                rest_cost: self.rules.rest.cost_points,
                autostart: self.autostart_item(),
                can_hide: self.can_hide(),
                game_locked: locked,
            };
            if let Some(choice) = menu::show(&response, self.menu_anchor, request, model) {
                self.apply_choice(&ctx, choice);
            }
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // The last move is reported before the engine is told to stop, so the
        // final save carries it.
        if let Some(position) = self.position.flush() {
            self.send(Command::SetWindowPosition(position));
        }
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown();
        }
    }
}

impl PetApp {
    fn apply_choice(&mut self, ctx: &egui::Context, choice: Choice) {
        let locked = is_game_locked(&self.snapshot);
        match choice {
            // Care actions are saved at once: the window between a care action
            // and the next debounced save is where a power-off loses it. A
            // locked game sends nothing (see `care_command`).
            Choice::Feed | Choice::Play | Choice::Rest => {
                if let Some(command) = care_command(choice, locked) {
                    self.send_and_save(command);
                }
            }
            Choice::SetAutostart(enabled) => self.set_autostart(enabled, Instant::now()),
            Choice::Hide => {
                if self.can_hide() {
                    self.set_visible(ctx, false);
                }
            }
            Choice::Quit => self.quit(ctx),
        }
        self.active_until = Instant::now() + ACTIVE_AFTER_INPUT;
    }

    fn paint(&self, ui: &mut egui::Ui, area: Rect, stage: Rect) {
        let now = Instant::now();
        let time = now.duration_since(self.started).as_secs_f64();
        let look = Look {
            expression: face(&self.snapshot, self.rules.need_max),
            reaction: self
                .reaction
                .map(|(reaction, since)| (reaction, now.duration_since(since).as_secs_f32())),
            sparkles: self
                .sparkles
                .map(|since| now.duration_since(since).as_secs_f32()),
        };
        character::paint(ui.painter(), stage, time, &look);

        if let Some(toast) = &self.toast {
            hud::toast(ui.painter(), stage, &toast.text, toast.kind);
        }

        let card = Rect::from_min_max(
            Pos2::new(area.left() + CARD_MARGIN, stage.bottom() + 4.0),
            Pos2::new(area.right() - CARD_MARGIN, area.bottom() - 4.0),
        );
        let warning = Warning::of(&self.snapshot, self.engine_stopped);
        ui.scope_builder(UiBuilder::new().max_rect(card), |ui| {
            hud::card(ui, &self.snapshot, self.rules.need_max, warning);
        });
    }
}

/// The engine command for a care choice; `None` for any other choice and for
/// every care choice while the game is locked. The menu already disables the
/// care items then; this is the second line, so nothing reaches the engine
/// either way.
fn care_command(choice: Choice, game_locked: bool) -> Option<Command> {
    if game_locked {
        return None;
    }
    match choice {
        Choice::Feed => Some(Command::Feed),
        Choice::Play => Some(Command::Play),
        Choice::Rest => Some(Command::Rest),
        Choice::SetAutostart(_) | Choice::Hide | Choice::Quit => None,
    }
}

/// The expression to draw. While the game is locked the engine's pet is a
/// made-up default, so the face stays neutral instead of mirroring it.
fn face(snapshot: &Snapshot, need_max: u32) -> Expression {
    if is_game_locked(snapshot) {
        Expression::Calm
    } else {
        Expression::of(snapshot, need_max)
    }
}

fn apply_visuals(ctx: &egui::Context) {
    let mut visuals = Visuals::dark();
    visuals.panel_fill = Color32::TRANSPARENT;
    visuals.window_fill = Color32::from_rgb(30, 34, 46);
    visuals.window_stroke = Stroke::new(1.0, theme::CARD_EDGE);
    visuals.override_text_color = Some(theme::TEXT);
    ctx.set_visuals(visuals);
}

/// A notice for a state file that was not read the normal way. Files from a
/// newer version are reported by the locked-game card (`pet.json`) or the
/// read-only warning (`cursors.json`) instead.
fn storage_notice(storage: &StorageStatus) -> Option<(String, ToastKind)> {
    let describe = |source: &LoadSource, what: &str| match source {
        LoadSource::Reset { .. } => {
            Some((format!("{what} bozuktu, sıfırdan başlandı"), ToastKind::Bad))
        }
        LoadSource::Backup { .. } => Some((format!("{what} yedekten yüklendi"), ToastKind::Info)),
        LoadSource::Migrated { .. } => {
            Some((format!("{what} yeni sürüme taşındı"), ToastKind::Info))
        }
        LoadSource::Primary | LoadSource::Missing | LoadSource::FutureVersion { .. } => None,
    };
    describe(&storage.pet_load, "Kayıt dosyası")
        .or_else(|| describe(&storage.cursors_load, "İzleme konumları"))
}

/// Writes `image` as a binary PPM, flattening transparency onto mid grey.
fn write_ppm(path: &std::path::Path, image: &egui::ColorImage) -> std::io::Result<()> {
    use std::io::Write;
    let [width, height] = image.resolution();
    let mut out = Vec::with_capacity(width * height * 3 + 32);
    write!(out, "P6\n{width} {height}\n255\n")?;
    for pixel in image.pixels() {
        // `Color32` is premultiplied: colour + (1 - alpha) * background.
        let behind = 255 - u16::from(pixel.a());
        let flatten = |channel: u8| (u16::from(channel) + behind * 110 / 255).min(255) as u8;
        out.extend_from_slice(&[flatten(pixel.r()), flatten(pixel.g()), flatten(pixel.b())]);
    }
    std::fs::write(path, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::LoadSource;

    fn storage(pet: LoadSource, cursors: LoadSource) -> StorageStatus {
        StorageStatus {
            pet_load: pet,
            cursors_load: cursors,
            read_only: false,
            last_save_error: None,
            last_saved_at_ms: None,
        }
    }

    #[test]
    fn a_normal_start_has_no_notice() {
        assert!(storage_notice(&storage(LoadSource::Primary, LoadSource::Missing)).is_none());
    }

    #[test]
    fn a_reset_pet_file_is_reported_as_bad_news() {
        let notice = storage_notice(&storage(
            LoadSource::Reset {
                reason: "broken".into(),
                corrupt_copy: None,
            },
            LoadSource::Primary,
        ));
        assert_eq!(notice.map(|(_, kind)| kind), Some(ToastKind::Bad));
    }

    #[test]
    fn a_backup_load_is_reported_and_the_pet_file_wins_over_the_cursors() {
        let (text, kind) = storage_notice(&storage(
            LoadSource::Backup { reason: "x".into() },
            LoadSource::Reset {
                reason: "y".into(),
                corrupt_copy: None,
            },
        ))
        .expect("a notice");
        assert!(text.starts_with("Kayıt dosyası"));
        assert_eq!(kind, ToastKind::Info);
    }

    #[test]
    fn care_choices_become_commands_only_while_the_game_is_open() {
        assert_eq!(care_command(Choice::Feed, false), Some(Command::Feed));
        assert_eq!(care_command(Choice::Play, false), Some(Command::Play));
        assert_eq!(care_command(Choice::Rest, false), Some(Command::Rest));
        for choice in [Choice::Feed, Choice::Play, Choice::Rest] {
            assert_eq!(care_command(choice, true), None, "{choice:?}");
        }
    }

    #[test]
    fn choices_that_are_not_care_never_become_commands() {
        for locked in [false, true] {
            for choice in [Choice::SetAutostart(true), Choice::Hide, Choice::Quit] {
                assert_eq!(care_command(choice, locked), None, "{choice:?}");
            }
        }
    }

    #[test]
    fn the_face_stays_neutral_while_the_game_is_locked() {
        // The engine's made-up default pet would look sad (a need is empty).
        let mut snapshot = Snapshot {
            revision: 1,
            at_ms: 0,
            hunger: 0,
            happiness: 100,
            energy: 100,
            mood: pet_core::Mood::Sad,
            points: 0,
            xp: 0,
            level: pet_core::LevelProgress {
                level: 1,
                xp_into_level: 0,
                xp_for_next_level: 100,
            },
            window_position: None,
            activity: pet_sources::ActivityStatus::Active,
            idle_kind: None,
            providers: Vec::new(),
            last_action: None,
            storage: storage(LoadSource::Missing, LoadSource::Missing),
        };
        assert_eq!(face(&snapshot, 100), Expression::Sad);
        snapshot.storage.pet_load = LoadSource::FutureVersion { found: 9 };
        assert_eq!(face(&snapshot, 100), Expression::Calm);
    }

    #[test]
    fn a_future_version_file_is_left_to_the_read_only_warning() {
        let notice = storage_notice(&storage(
            LoadSource::FutureVersion { found: 9 },
            LoadSource::Primary,
        ));
        assert!(notice.is_none());
    }

    #[test]
    fn ppm_flattening_keeps_opaque_pixels_and_greys_transparent_ones() {
        let image = egui::ColorImage::new(
            [2, 1],
            vec![Color32::from_rgb(10, 20, 30), Color32::TRANSPARENT],
        );
        let path = std::env::temp_dir().join(format!("vg-ppm-{}.ppm", std::process::id()));
        write_ppm(&path, &image).expect("write");
        let bytes = std::fs::read(&path).expect("read");
        let _ = std::fs::remove_file(&path);
        let pixels = &bytes[bytes.len() - 6..];
        assert_eq!(pixels, &[10, 20, 30, 110, 110, 110]);
    }
}
