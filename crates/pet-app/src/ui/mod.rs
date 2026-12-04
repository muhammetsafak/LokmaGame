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
//! at [`ACTIVE_FRAME`]. A hidden window draws no frames; only the per-frame
//! bookkeeping (`logic`) runs, and only when the tray or a timer wakes the app:
//! the exit timer, the updater's timers and, while a tray icon exists, one slow
//! timer ([`TRAY_REFRESH`]) so that the icon keeps following the pet's mood.
//! While an activity streak is running down (it is above zero and the user is
//! idle, but not yet away) that timer is [`STREAK_REFRESH`] instead, so the
//! tray's warning is not missed in the short window before the streak breaks.

mod character;
mod hud;
mod menu;
mod sprite;
mod tray;
mod window;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, Key, PointerButton, Pos2, Rect, Sense, Stroke, StrokeKind, UiBuilder, Vec2,
    ViewportCommand, Visuals,
};
use pet_core::{Rules, StreakPhase, StreakStatus};

use crate::autostart::{Autostart, AutostartError};
use crate::engine::{ActionRecord, Command, Runtime, Snapshot, StorageStatus};
use crate::paths::DataPaths;
use crate::settings::{SettingsFile, SettingsStore};
use crate::startup::unix_now_ms;
use crate::store::{LoadSource, StoreError};
use crate::update::{UpdateHandle, UpdateState, hand_over};
use character::{Expression, Look, Nudge, REACTION_SECONDS, Reaction};
use hud::{ToastKind, Warning, is_game_locked};
use menu::{AutostartItem, Choice, MenuModel, Request, UpdateCheckItem, update_entry};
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

/// How often a hidden window wakes up to look at the pet again, so that the
/// tray icon follows its expression. The expression changes over minutes (a
/// need running low), so this is far from time-critical and the wake-up is
/// next to free.
const TRAY_REFRESH: Duration = Duration::from_secs(30);
/// The hidden window's wake-up while a streak is running down. The warning
/// phase before a break is a minute long, so 30 seconds could miss it.
const STREAK_REFRESH: Duration = Duration::from_secs(5);

/// How long a toast stays.
const TOAST_SECONDS: f32 = 3.5;
/// A start-up notice (recovered save file) stays longer.
const NOTICE_SECONDS: f32 = 8.0;
/// An installed update waits this long before the app restarts, so that the
/// toast announcing it can be read.
const RESTART_DELAY: Duration = Duration::from_millis(1500);
/// The updater picks up an installation request within moments. If its state
/// is still what it was when the user asked this long afterwards, the attempt
/// came and went unseen (it failed between two frames) or was ignored.
const ATTEMPT_GRACE: Duration = Duration::from_secs(2);

/// Top part of the window: the pet and its toast.
const STAGE_HEIGHT: f32 = 176.0;
/// Gap between the window edge and the HUD card.
const CARD_MARGIN: f32 = 8.0;

/// Colours. The app has no design system yet; these are its first tokens and
/// every colour used by the UI comes from here.
pub(crate) mod theme {
    use eframe::egui::Color32;

    // The pet's pixel-art palette (`sprite.rs`), shared by the character and
    // the tray icon: body, its light and shade, a dark outline (readable on a
    // light and on a dark taskbar), and the sad pet's blue-grey counterparts.
    pub const BODY: Color32 = Color32::from_rgb(255, 176, 104);
    pub const BODY_LIGHT: Color32 = Color32::from_rgb(255, 204, 150);
    pub const BODY_SHADE: Color32 = Color32::from_rgb(214, 126, 66);
    pub const OUTLINE: Color32 = Color32::from_rgb(98, 50, 30);
    pub const BODY_SAD: Color32 = Color32::from_rgb(150, 170, 200);
    pub const BODY_SAD_LIGHT: Color32 = Color32::from_rgb(190, 205, 226);
    pub const BODY_SAD_SHADE: Color32 = Color32::from_rgb(112, 130, 164);
    pub const OUTLINE_SAD: Color32 = Color32::from_rgb(48, 58, 88);
    pub const SHINE: Color32 = Color32::from_rgb(255, 250, 240);
    pub const SHADOW: Color32 = Color32::from_black_alpha(70);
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
        "Lokma Game",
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
    streak_watch: StreakWatch,
    phase_clock: PhaseClock,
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

    /// `settings.json`, where the update-check choice is kept; `None` when the
    /// data directory cannot be resolved (the choice then cannot be saved).
    settings_path: Option<PathBuf>,
    /// The update-check choice as the menu shows it.
    update_check_on: bool,
    /// The updater's state as of the last frame, to notice what changed.
    update_state: UpdateState,
    /// The version the updater last offered; what a retry names.
    offered_version: Option<String>,
    /// An installation the user asked for that has not ended yet. The UI keeps
    /// this itself: the updater's states between two frames are never seen,
    /// and a quick failure (an unwritable folder, no network) can come and go
    /// in between.
    install_attempt: Option<InstallAttempt>,
    /// Set when an installation failed in a way worth another try.
    retry_version: Option<String>,
    /// An update was installed: restart into it at this moment.
    restart_at: Option<Instant>,
    /// The window is closing to restart into the installed update.
    relaunch_on_exit: bool,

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
        let snapshot = runtime.snapshot();
        let tray = match Tray::new(&cc.egui_ctx, tray_face(&snapshot, rules.need_max)) {
            Ok(tray) => Some(tray),
            Err(err) => {
                eprintln!("lokmagame: the tray icon is unavailable: {err}");
                None
            }
        };

        let now = Instant::now();
        let toast = storage_notice(&snapshot.storage).map(|(text, kind)| Toast {
            text,
            kind,
            until: now + Duration::from_secs_f32(NOTICE_SECONDS),
        });
        let seen_action_seq = snapshot.last_action.map_or(0, |record| record.seq);
        let snapshot_streak = snapshot.streak;
        let visible = !options.start_hidden;
        let mut autostart_needs_install = false;
        let autostart = match Autostart::system() {
            Ok(autostart) => Some(autostart),
            Err(err) => {
                autostart_needs_install = matches!(err, AutostartError::Translocated(_));
                eprintln!("lokmagame: {err}");
                None
            }
        };

        // Wakes the app when the updater's state changes, also while the window
        // is hidden. A run without an updater (a screenshot) has no hook to set.
        if let Some(updater) = runtime.updater() {
            let ctx = cc.egui_ctx.clone();
            updater.set_repaint_hook(move || ctx.request_repaint());
        }
        let update_state = runtime
            .updater()
            .map_or(UpdateState::Disabled, UpdateHandle::state);
        let update_check_on = runtime.updater().is_some() && update_state != UpdateState::Disabled;
        let settings_path = DataPaths::resolve().ok().map(|paths| paths.settings_file());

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
            streak_watch: StreakWatch::new(&snapshot_streak),
            phase_clock: PhaseClock::new(snapshot_streak.phase, now),
            reaction: None,
            sparkles: None,
            toast,
            active_until: now + ACTIVE_AFTER_INPUT,
            menu_anchor: Pos2::new(window::WINDOW_SIZE.x / 2.0, STAGE_HEIGHT / 2.0),
            menu_open_requested: false,
            autostart,
            autostart_enabled: None,
            autostart_needs_install,
            settings_path,
            update_check_on,
            update_state,
            offered_version: None,
            install_attempt: None,
            retry_version: None,
            restart_at: None,
            relaunch_on_exit: false,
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
                        eprintln!("lokmagame: {err}");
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
                eprintln!("lokmagame: {err}");
                self.refresh_autostart();
                self.set_toast(
                    "Açılışta başlatma değiştirilemedi".to_owned(),
                    ToastKind::Bad,
                    now,
                );
            }
        }
    }

    // -- updates ---------------------------------------------------------------

    fn updater(&self) -> Option<&UpdateHandle> {
        self.runtime.as_ref().and_then(Runtime::updater)
    }

    fn update_check_item(&self) -> UpdateCheckItem {
        match (self.updater().is_some(), self.update_check_on) {
            (false, _) => UpdateCheckItem::Unavailable,
            (true, true) => UpdateCheckItem::On,
            (true, false) => UpdateCheckItem::Off,
        }
    }

    /// Applies the state the update-check box now shows. The choice is written
    /// to `settings.json` first; checks are only switched on once that worked,
    /// so a choice that would not survive a restart is never half-applied.
    /// Switching them off always takes effect now: that is the safe direction,
    /// and a failed write is reported.
    fn set_update_check(&mut self, enabled: bool, now: Instant) {
        if self.updater().is_none() {
            return;
        }
        let saved = match &self.settings_path {
            Some(path) => save_update_check(path, enabled),
            None => Err(SettingsSaveError::Failed),
        };
        let (text, kind) = match (saved, enabled) {
            (Ok(()), true) => ("Güncellemeler otomatik denetlenecek", ToastKind::Info),
            (Ok(()), false) => ("Otomatik güncelleme denetimi kapatıldı", ToastKind::Info),
            (Err(SettingsSaveError::Newer), true) => (
                "Ayar dosyası daha yeni bir sürümden, değiştirilemedi",
                ToastKind::Bad,
            ),
            (Err(SettingsSaveError::Failed), true) => {
                ("Ayar kaydedilemedi, denetim açılmadı", ToastKind::Bad)
            }
            (Err(_), false) => (
                "Denetim bu oturum için kapatıldı, ama ayar kaydedilemedi",
                ToastKind::Bad,
            ),
        };
        if saved.is_ok() || !enabled {
            self.update_check_on = enabled;
            if let Some(updater) = self.updater() {
                updater.set_enabled(enabled);
            }
        }
        self.set_toast(text.to_owned(), kind, now);
    }

    /// The user picked the update entry (menu or tray): download and install.
    /// Nothing is installed without this. The attempt is noted here, so that
    /// its end is reported whatever the updater's states look like from the
    /// UI's frames.
    fn start_update(&mut self, now: Instant) {
        if self.install_attempt.is_some() {
            return;
        }
        let Some(updater) = self.updater() else {
            return;
        };
        updater.install();
        self.install_attempt = Some(InstallAttempt::new(self.update_state.clone(), now));
        self.retry_version = None;
        self.sync_tray_update();
    }

    /// Puts the update entry in the tray menu, or takes it out.
    fn sync_tray_update(&mut self) {
        let entry = update_entry(&self.update_state, self.retry_version.as_deref());
        if let Some(tray) = self.tray.as_mut() {
            tray.show_update(entry.as_ref());
        }
    }

    /// Makes the tray icon show the pet's expression. Runs with every
    /// bookkeeping pass, so it also works while the window is hidden; it only
    /// touches the tray when the expression changed.
    fn sync_tray_icon(&mut self) {
        let expression = tray_face(&self.snapshot, self.rules.need_max);
        if let Some(tray) = self.tray.as_mut() {
            tray.show_expression(expression);
        }
    }

    /// Follows the updater: refreshes the tray entry, tells the user about
    /// the download, a failed installation and the restart.
    fn follow_updater(&mut self, ctx: &egui::Context, now: Instant) {
        let Some(state) = self.updater().map(UpdateHandle::state) else {
            return;
        };
        if state != self.update_state {
            self.update_state = state.clone();
            // A retry offer belongs to the failure it came with.
            self.retry_version = None;
            if let UpdateState::Available { version } = &state {
                self.offered_version = Some(version.clone());
            }
            self.sync_tray_update();
            match &state {
                UpdateState::Downloading => {
                    self.set_toast("Güncelleme indiriliyor…".to_owned(), ToastKind::Info, now);
                }
                UpdateState::ReadyToRestart => {
                    self.set_toast(
                        "Güncelleme kuruldu, yeniden başlatılıyor…".to_owned(),
                        ToastKind::Good,
                        now,
                    );
                    self.restart_at = Some(now + RESTART_DELAY);
                }
                _ => {}
            }
            self.active_until = self.active_until.max(now + ACTIVE_AFTER_INPUT);
        }

        let Some(attempt) = self.install_attempt.as_mut() else {
            return;
        };
        match attempt.judge(&state, now) {
            AttemptStatus::Pending => {}
            AttemptStatus::Restarting | AttemptStatus::Dropped => self.install_attempt = None,
            AttemptStatus::Failed(text) => {
                self.install_attempt = None;
                self.set_toast(text, ToastKind::Bad, now);
                if let UpdateState::Failed { reason } = &state
                    && is_retryable(reason.code)
                {
                    self.retry_version = self.offered_version.clone();
                }
                self.sync_tray_update();
                // A failure the user started from the tray must be seen.
                if !self.visible {
                    self.set_visible(ctx, true);
                }
                self.active_until = self.active_until.max(now + ACTIVE_AFTER_INPUT);
            }
        }
    }

    /// Closes the window once an installed update has had its moment on
    /// screen; `on_exit` then starts the new version.
    fn restart_if_due(&mut self, ctx: &egui::Context, now: Instant) {
        if self.restart_at.is_some_and(|at| now >= at) {
            self.restart_at = None;
            self.relaunch_on_exit = true;
            self.quit(ctx);
        }
    }

    /// Quit chosen by the user: no restart into an update, even one that has
    /// just been installed (it is used at the next start).
    fn quit_for_good(&mut self, ctx: &egui::Context) {
        self.restart_at = None;
        self.relaunch_on_exit = false;
        self.quit(ctx);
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

    /// Tells the user once they are back that their streak broke while they
    /// were away. Runs with every bookkeeping pass; a hidden window keeps the
    /// notice waiting until it is shown, since nobody would see the toast.
    fn follow_streak(&mut self, now: Instant) {
        self.phase_clock.observe(self.snapshot.streak.phase, now);
        if is_game_locked(&self.snapshot) {
            return;
        }
        if self
            .streak_watch
            .observe(&self.snapshot.streak, self.visible)
        {
            self.set_toast("Seri bozuldu".to_owned(), ToastKind::Bad, now);
            self.active_until = self.active_until.max(now + ACTIVE_AFTER_INPUT);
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
                TrayCommand::Update => self.start_update(Instant::now()),
                TrayCommand::Quit => self.quit_for_good(ctx),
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
                        eprintln!("lokmagame: cannot write the screenshot: {err}");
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
        next_wake(&WakeInputs {
            visible: self.visible,
            animating: self.reaction.is_some()
                || self.sparkles.is_some()
                || warn_is_lively(&self.snapshot, self.phase_clock.age(now), &self.rules)
                || now < self.active_until
                || self.position.is_pending(),
            has_tray: self.tray.is_some(),
            streak_running_down: streak_running_down(
                &self.snapshot,
                self.phase_clock.age(now),
                &self.rules,
            ),
            restart_in: self.restart_at.map(|at| at.saturating_duration_since(now)),
            install_grace_in: self
                .install_attempt
                .as_ref()
                .filter(|attempt| !attempt.saw_progress)
                .map(|attempt| attempt.grace_left(now)),
            exit_in: self
                .options
                .exit_after
                .map(|limit| limit.saturating_sub(now.duration_since(self.started))),
            screenshot: self.options.screenshot.is_some(),
        })
    }
}

/// What decides when the app next needs to run.
struct WakeInputs {
    visible: bool,
    /// Something moves (a reaction, sparkles, recent input, a window move).
    animating: bool,
    has_tray: bool,
    /// The streak is above zero and the user idle, but not yet away.
    streak_running_down: bool,
    restart_in: Option<Duration>,
    install_grace_in: Option<Duration>,
    exit_in: Option<Duration>,
    screenshot: bool,
}

/// The soonest of the moments the app has to run, if any. A visible window
/// wants frames; a hidden one wants none of its own, only the tray icon's slow
/// refresh and the timers of the updater and the developer switches.
fn next_wake(inputs: &WakeInputs) -> Option<Duration> {
    let mut next: Option<Duration> = None;
    let mut want = |duration: Duration| {
        next = Some(next.map_or(duration, |current| current.min(duration)));
    };
    if inputs.visible {
        want(if inputs.animating {
            ACTIVE_FRAME
        } else {
            CALM_FRAME
        });
    } else if inputs.has_tray {
        // Hidden: the tray (or a timer) wakes the app; this slow one keeps the
        // tray icon's expression current, a little faster while a streak is
        // about to break.
        want(if inputs.streak_running_down {
            STREAK_REFRESH
        } else {
            TRAY_REFRESH
        });
    }
    for duration in [inputs.restart_in, inputs.install_grace_in, inputs.exit_in]
        .into_iter()
        .flatten()
    {
        want(duration);
    }
    if inputs.screenshot {
        want(Duration::from_millis(100));
    }
    next
}

impl eframe::App for PetApp {
    /// Runs before every frame and, unlike `ui`, also while the window is
    /// hidden; so tray commands and bookkeeping live here.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let now = Instant::now();
        self.drain_tray(ctx);
        self.follow_updater(ctx, now);
        self.restart_if_due(ctx, now);
        self.refresh_snapshot(now);
        self.follow_streak(now);
        self.sync_tray_icon();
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
            let nudge = nudge_of(&self.snapshot).map(Nudge::text);
            response.widget_info(|| {
                let label = if locked {
                    format!(
                        "Evcil hayvan. {} {} Menüyü açmak için sağ tıklayın ya da Enter'a basın",
                        hud::LOCKED_TITLE,
                        hud::LOCKED_REASON
                    )
                } else {
                    format!(
                        "Evcil hayvan, {}.{} Menüyü açmak için sağ tıklayın ya da Enter'a basın",
                        mood.to_lowercase(),
                        nudge.map_or_else(String::new, |text| format!(" {text}"))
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
                update_check: self.update_check_item(),
                update: self.update_state.clone(),
                retry_version: self.retry_version.clone(),
                can_hide: self.can_hide(),
                game_locked: locked,
            };
            if let Some(choice) = menu::show(&response, self.menu_anchor, request, &model) {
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
        // The plan comes out of the updater, which lives inside the runtime, so
        // it is taken first. The runtime is then shut down (saving) and its
        // instance lock released before the new version starts.
        let plan = if self.relaunch_on_exit {
            self.updater().and_then(UpdateHandle::relaunch_plan)
        } else {
            None
        };
        if let Some(runtime) = self.runtime.take() {
            match plan {
                Some(plan) => {
                    if let Err(err) = hand_over(runtime, &plan) {
                        eprintln!("lokmagame: the updated version could not be started: {err}");
                    }
                }
                None => runtime.shutdown(),
            }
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
            Choice::SetUpdateCheck(enabled) => self.set_update_check(enabled, Instant::now()),
            Choice::InstallUpdate => self.start_update(Instant::now()),
            Choice::Hide => {
                if self.can_hide() {
                    self.set_visible(ctx, false);
                }
            }
            Choice::Quit => self.quit_for_good(ctx),
        }
        self.active_until = Instant::now() + ACTIVE_AFTER_INPUT;
    }

    fn paint(&self, ui: &mut egui::Ui, area: Rect, stage: Rect) {
        let now = Instant::now();
        let time = now.duration_since(self.started).as_secs_f64();
        let look = Look {
            expression: face(&self.snapshot, self.rules.need_max),
            nudge: nudge_of(&self.snapshot),
            nudge_lively: warn_is_lively(&self.snapshot, self.phase_clock.age(now), &self.rules),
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
            hud::card(
                ui,
                &self.snapshot,
                self.rules.need_max,
                &self.rules.streak_tiers,
                warning,
            );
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
        Choice::SetAutostart(_)
        | Choice::SetUpdateCheck(_)
        | Choice::InstallUpdate
        | Choice::Hide
        | Choice::Quit => None,
    }
}

/// Why the update-check choice could not be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsSaveError {
    /// `settings.json` was written by a newer version and is left alone.
    Newer,
    Failed,
}

/// Writes the update-check choice to `settings.json`, keeping every other
/// setting as it is.
fn save_update_check(path: &Path, enabled: bool) -> Result<(), SettingsSaveError> {
    let mut store = SettingsStore::new(path);
    let loaded = store
        .load(unix_now_ms(), SettingsFile::default)
        .map_err(|err| {
            eprintln!("lokmagame: cannot read the settings: {err}");
            SettingsSaveError::Failed
        })?;
    let mut settings = loaded.document;
    settings.update_check_enabled = enabled;
    store.save(&settings).map_err(|err| match err {
        StoreError::ReadOnly => SettingsSaveError::Newer,
        other => {
            eprintln!("lokmagame: cannot save the settings: {other}");
            SettingsSaveError::Failed
        }
    })
}

/// An installation the user asked for, followed until it ends.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallAttempt {
    /// The updater's state when the user asked.
    from: UpdateState,
    requested: Instant,
    /// The updater was seen downloading: the request was taken up.
    saw_progress: bool,
}

/// Where an installation attempt stands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AttemptStatus {
    Pending,
    /// Installed: the restart takes over.
    Restarting,
    /// Ended without anything to say (checks were switched off meanwhile).
    Dropped,
    /// Did not end in a restart; the text says why.
    Failed(String),
}

impl InstallAttempt {
    fn new(from: UpdateState, requested: Instant) -> Self {
        Self {
            from,
            requested,
            saw_progress: false,
        }
    }

    /// How long until an attempt that shows no progress counts as failed.
    fn grace_left(&self, now: Instant) -> Duration {
        (self.requested + ATTEMPT_GRACE).saturating_duration_since(now)
    }

    /// Judges the attempt from the updater's state now. The updater's own
    /// failure states come and go between two frames, so this never relies on
    /// having seen the download: any state other than the one the user asked
    /// from, and other than a restart, means the installation did not work.
    fn judge(&mut self, state: &UpdateState, now: Instant) -> AttemptStatus {
        match state {
            UpdateState::ReadyToRestart => return AttemptStatus::Restarting,
            UpdateState::Downloading => {
                self.saw_progress = true;
                return AttemptStatus::Pending;
            }
            UpdateState::Disabled => return AttemptStatus::Dropped,
            _ => {}
        }
        if *state == self.from && !self.saw_progress {
            // Nothing has happened yet, or the whole attempt failed back into
            // the same state; the grace period tells the two apart.
            return if now.saturating_duration_since(self.requested) >= ATTEMPT_GRACE {
                AttemptStatus::Failed(install_failure_text(state))
            } else {
                AttemptStatus::Pending
            };
        }
        AttemptStatus::Failed(install_failure_text(state))
    }
}

/// Whether the updater still holds the release after an installation failed
/// with `code`, so that asking again does something. An allow list on purpose:
/// after a failed download the updater forgets the release and checks again,
/// so a download failure (and any failure of the check itself) leaves nothing
/// to install, and a "try again" entry for it would do nothing.
fn is_retryable(code: &str) -> bool {
    matches!(
        code,
        "hash_mismatch"
            | "verify_failed"
            | "archive_invalid"
            | "unsafe_archive_entry"
            | "unexpected_archive_entry"
            | "archive_incomplete"
            | "archive_too_large"
            | "install_failed"
    )
}

/// What to tell the user when an installation ended without a restart. `state` is
/// what the updater shows afterwards: a failure with its reason, or (the
/// updater having moved on) anything else. A single failed signature or hash
/// is not called tampering: it may as well be a bad download.
fn install_failure_text(state: &UpdateState) -> String {
    let text = match state {
        UpdateState::Failed { reason } if reason.is_not_writable() => {
            "Güncelleme kurulamadı: uygulama klasörüne yazılamıyor, yeni sürümü elle kurun"
        }
        UpdateState::Failed { reason } => match reason.code {
            "download_failed" | "download_too_large" => {
                "Güncelleme indirilemedi, bağlantınızı kontrol edin"
            }
            "hash_mismatch" | "verify_failed" => {
                "Güncelleme doğrulanamadığı için kurulmadı, menüden tekrar deneyebilirsiniz"
            }
            _ => "Güncelleme kurulamadı, daha sonra tekrar deneyin",
        },
        _ => "Güncelleme kurulamadı, daha sonra tekrar deneyin",
    };
    text.to_owned()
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

/// How the pet calls for the user, from the streak's phase. Nothing while the
/// game is locked (the streak is a made-up default then). A streak at zero
/// has nothing to lose, so the warning phase says nothing; being away is
/// called out whatever the streak was.
fn nudge_of(snapshot: &Snapshot) -> Option<Nudge> {
    if is_game_locked(snapshot) {
        return None;
    }
    match snapshot.streak.phase {
        StreakPhase::AtRisk if snapshot.streak.streak_ms > 0 => Some(Nudge::Warn),
        StreakPhase::Away => Some(Nudge::Call),
        StreakPhase::Steady | StreakPhase::Counting | StreakPhase::AtRisk => None,
    }
}

/// The tray icon's expression: the pet's face, but worried while it is
/// calling for the user (the window may be hidden, the tray is then the only
/// place to notice). A sad pet stays sad: that face already stands out and
/// says more.
fn tray_face(snapshot: &Snapshot, need_max: u32) -> Expression {
    let expression = face(snapshot, need_max);
    if nudge_of(snapshot).is_some() && expression != Expression::Sad {
        Expression::Worried
    } else {
        expression
    }
}

/// How long the streak's phase has been what it is, as the UI saw it. The
/// engine freezes `away_ms` while the activity meter is paused (a locked
/// screen, a game left locked by a newer save), so a phase can stay put for
/// hours; the fast timers below must not run for as long as that.
#[derive(Debug, Clone, Copy)]
struct PhaseClock {
    phase: StreakPhase,
    since: Instant,
}

impl PhaseClock {
    fn new(phase: StreakPhase, now: Instant) -> Self {
        Self { phase, since: now }
    }

    fn observe(&mut self, phase: StreakPhase, now: Instant) {
        if phase != self.phase {
            *self = Self::new(phase, now);
        }
    }

    fn age(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.since)
    }
}

/// Whether the warning still hops, which runs at the fast frame rate: for the
/// length of the warning phase after the UI saw it begin, no longer. A phase
/// that outlasts it is frozen (the screen is locked, say), and the pet then
/// only keeps its bubble, at the calm frame rate.
fn warn_is_lively(snapshot: &Snapshot, phase_age: Duration, rules: &Rules) -> bool {
    nudge_of(snapshot) == Some(Nudge::Warn)
        && phase_age < Duration::from_millis(rules.streak_warn_ms)
}

/// The streak is above zero and the user has stopped, but the break is still
/// ahead: the stretch in which a hidden window must look often. Counting and
/// at-risk together take at most `streak_break_ms`; a phase that has lasted
/// longer than that is frozen, and the slow interval is enough.
fn streak_running_down(snapshot: &Snapshot, phase_age: Duration, rules: &Rules) -> bool {
    !is_game_locked(snapshot)
        && snapshot.streak.streak_ms > 0
        && matches!(
            snapshot.streak.phase,
            StreakPhase::Counting | StreakPhase::AtRisk
        )
        && phase_age < Duration::from_millis(rules.streak_break_ms)
}

/// Notices that a streak broke, to tell the user when they are back. The
/// streak only ever grows until it breaks, so a lower value than the last one
/// seen is a break, whenever the UI got to look. The one blind spot: a window
/// that is hidden and has no tray never wakes (it can only be hidden through
/// the tray, so this is `--start-hidden` after the tray failed), and a streak
/// that broke and regrew past its old value in that time goes unnoticed.
#[derive(Debug, Clone, Copy)]
struct StreakWatch {
    seen_streak_ms: u64,
    /// A break the user has not been told about yet.
    broken: bool,
}

impl StreakWatch {
    fn new(streak: &StreakStatus) -> Self {
        Self {
            seen_streak_ms: streak.streak_ms,
            broken: false,
        }
    }

    /// Takes a new look at the streak. `true` once, when a break is known, the
    /// user is back (the phase is no longer `Away`) and the window is shown.
    fn observe(&mut self, streak: &StreakStatus, window_shown: bool) -> bool {
        if streak.streak_ms < self.seen_streak_ms {
            self.broken = true;
        }
        self.seen_streak_ms = streak.streak_ms;
        let due = self.broken && streak.phase != StreakPhase::Away && window_shown;
        if due {
            self.broken = false;
        }
        due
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

    fn quiet(visible: bool, has_tray: bool) -> WakeInputs {
        WakeInputs {
            visible,
            animating: false,
            has_tray,
            streak_running_down: false,
            restart_in: None,
            install_grace_in: None,
            exit_in: None,
            screenshot: false,
        }
    }

    #[test]
    fn a_hidden_window_with_a_tray_wakes_slowly_to_refresh_the_icon() {
        assert_eq!(next_wake(&quiet(false, true)), Some(TRAY_REFRESH));
        assert!(TRAY_REFRESH >= Duration::from_secs(10), "not a busy timer");
    }

    #[test]
    fn a_hidden_window_without_a_tray_sleeps_until_something_wakes_it() {
        assert_eq!(next_wake(&quiet(false, false)), None);
    }

    #[test]
    fn a_visible_window_draws_calmly_or_actively() {
        assert_eq!(next_wake(&quiet(true, true)), Some(CALM_FRAME));
        let animating = WakeInputs {
            animating: true,
            ..quiet(true, true)
        };
        assert_eq!(next_wake(&animating), Some(ACTIVE_FRAME));
        // Shown, the tray refresh adds nothing: frames already run.
        assert!(CALM_FRAME < TRAY_REFRESH);
    }

    #[test]
    fn the_soonest_timer_wins_also_while_hidden() {
        let soon = Duration::from_secs(2);
        let inputs = WakeInputs {
            exit_in: Some(soon),
            restart_in: Some(Duration::from_secs(5)),
            ..quiet(false, true)
        };
        assert_eq!(next_wake(&inputs), Some(soon));
        let timer_only = WakeInputs {
            exit_in: Some(soon),
            ..quiet(false, false)
        };
        assert_eq!(next_wake(&timer_only), Some(soon));
        let shot = WakeInputs {
            screenshot: true,
            ..quiet(true, false)
        };
        assert_eq!(next_wake(&shot), Some(Duration::from_millis(100)));
    }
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
            for choice in [
                Choice::SetAutostart(true),
                Choice::SetUpdateCheck(true),
                Choice::InstallUpdate,
                Choice::Hide,
                Choice::Quit,
            ] {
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
            streak: pet_core::StreakStatus {
                streak_ms: 0,
                bonus_percent: 0,
                next_tier_ms: None,
                phase: pet_core::StreakPhase::Steady,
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

    fn snapshot_with(streak_ms: u64, phase: StreakPhase, pet_load: LoadSource) -> Snapshot {
        Snapshot {
            revision: 1,
            at_ms: 0,
            hunger: 100,
            happiness: 100,
            energy: 100,
            mood: pet_core::Mood::Content,
            points: 0,
            xp: 0,
            level: pet_core::LevelProgress {
                level: 1,
                xp_into_level: 0,
                xp_for_next_level: 100,
            },
            streak: StreakStatus {
                streak_ms,
                bonus_percent: 0,
                next_tier_ms: Some(900_000),
                phase,
            },
            window_position: None,
            activity: pet_sources::ActivityStatus::Active,
            idle_kind: None,
            providers: Vec::new(),
            last_action: None,
            storage: storage(pet_load, LoadSource::Missing),
        }
    }

    fn playing(streak_ms: u64, phase: StreakPhase) -> Snapshot {
        snapshot_with(streak_ms, phase, LoadSource::Primary)
    }

    #[test]
    fn a_warning_needs_a_streak_to_lose() {
        assert_eq!(nudge_of(&playing(0, StreakPhase::AtRisk)), None);
        assert_eq!(
            nudge_of(&playing(60_000, StreakPhase::AtRisk)),
            Some(Nudge::Warn)
        );
    }

    #[test]
    fn being_away_is_called_out_with_or_without_a_streak() {
        for streak_ms in [0, 60_000] {
            assert_eq!(
                nudge_of(&playing(streak_ms, StreakPhase::Away)),
                Some(Nudge::Call),
                "streak {streak_ms}"
            );
        }
    }

    #[test]
    fn a_pet_that_has_the_users_attention_does_not_nudge() {
        for phase in [StreakPhase::Steady, StreakPhase::Counting] {
            for streak_ms in [0, 60_000] {
                assert_eq!(nudge_of(&playing(streak_ms, phase)), None, "{phase:?}");
            }
        }
    }

    #[test]
    fn a_locked_game_never_nudges() {
        let future = LoadSource::FutureVersion { found: 9 };
        for phase in [StreakPhase::AtRisk, StreakPhase::Away] {
            let snapshot = snapshot_with(60_000, phase, future.clone());
            assert_eq!(nudge_of(&snapshot), None, "{phase:?}");
            assert_eq!(tray_face(&snapshot, 100), Expression::Calm);
            assert!(!streak_running_down(
                &snapshot,
                Duration::ZERO,
                &Rules::default()
            ));
            assert!(!warn_is_lively(
                &snapshot,
                Duration::ZERO,
                &Rules::default()
            ));
        }
    }

    #[test]
    fn the_tray_turns_worried_while_the_pet_calls_but_keeps_a_sad_face() {
        let calm = playing(60_000, StreakPhase::Steady);
        assert_eq!(tray_face(&calm, 100), Expression::Happy);
        for (streak_ms, phase) in [(60_000, StreakPhase::AtRisk), (0, StreakPhase::Away)] {
            assert_eq!(
                tray_face(&playing(streak_ms, phase), 100),
                Expression::Worried
            );
        }
        // No streak to lose: the warning phase changes nothing.
        assert_eq!(
            tray_face(&playing(0, StreakPhase::AtRisk), 100),
            Expression::Happy
        );
        let mut sad = playing(0, StreakPhase::Away);
        sad.mood = pet_core::Mood::Sad;
        assert_eq!(tray_face(&sad, 100), Expression::Sad);
    }

    #[test]
    fn a_break_is_announced_once_when_the_user_is_back() {
        let status = |streak_ms, phase| playing(streak_ms, phase).streak;
        let mut watch = StreakWatch::new(&status(600_000, StreakPhase::Steady));
        // Running down, then broken while away: nothing to say yet.
        assert!(!watch.observe(&status(600_000, StreakPhase::AtRisk), true));
        assert!(!watch.observe(&status(0, StreakPhase::Away), true));
        assert!(!watch.observe(&status(0, StreakPhase::Away), true));
        // Back: once.
        assert!(watch.observe(&status(0, StreakPhase::Steady), true));
        assert!(!watch.observe(&status(5_000, StreakPhase::Steady), true));
    }

    #[test]
    fn a_break_noticed_only_after_the_return_is_announced_too() {
        // A hidden window looks rarely: the first look may be after the user
        // came back and the new streak started growing.
        let status = |streak_ms| playing(streak_ms, StreakPhase::Steady).streak;
        let mut watch = StreakWatch::new(&status(600_000));
        assert!(watch.observe(&status(20_000), true));
    }

    #[test]
    fn a_break_waits_for_the_window_to_be_shown() {
        let status = |streak_ms| playing(streak_ms, StreakPhase::Steady).streak;
        let mut watch = StreakWatch::new(&status(600_000));
        assert!(!watch.observe(&status(20_000), false));
        assert!(!watch.observe(&status(25_000), false));
        assert!(watch.observe(&status(30_000), true));
        assert!(!watch.observe(&status(35_000), true));
    }

    #[test]
    fn a_growing_streak_or_none_is_never_a_break() {
        let status = |streak_ms| playing(streak_ms, StreakPhase::Steady).streak;
        let mut watch = StreakWatch::new(&status(0));
        for streak_ms in [0, 0, 5_000, 5_000, 90_000] {
            assert!(!watch.observe(&status(streak_ms), true), "{streak_ms}");
        }
    }

    #[test]
    fn a_hidden_window_looks_every_few_seconds_while_a_streak_runs_down() {
        let down = |visible| WakeInputs {
            streak_running_down: true,
            ..quiet(visible, true)
        };
        assert_eq!(next_wake(&down(false)), Some(STREAK_REFRESH));
        assert!(STREAK_REFRESH <= Duration::from_secs(5));
        // Shown, frames already run.
        assert_eq!(next_wake(&down(true)), Some(CALM_FRAME));
    }

    #[test]
    fn the_running_down_stretch_is_a_streak_above_zero_while_counting_or_at_risk() {
        let rules = Rules::default();
        let now = Duration::ZERO;
        for phase in [StreakPhase::Counting, StreakPhase::AtRisk] {
            assert!(
                streak_running_down(&playing(60_000, phase), now, &rules),
                "{phase:?}"
            );
            assert!(
                !streak_running_down(&playing(0, phase), now, &rules),
                "{phase:?}"
            );
        }
        for phase in [StreakPhase::Steady, StreakPhase::Away] {
            assert!(
                !streak_running_down(&playing(60_000, phase), now, &rules),
                "{phase:?}"
            );
        }
        // Not running down: the hidden window keeps today's slow interval.
        assert_eq!(next_wake(&quiet(false, true)), Some(TRAY_REFRESH));
    }

    #[test]
    fn a_warning_hops_only_for_the_length_of_the_warning_phase() {
        let rules = Rules::default();
        let at_risk = playing(60_000, StreakPhase::AtRisk);
        let warn = Duration::from_millis(rules.streak_warn_ms);
        assert!(warn_is_lively(&at_risk, Duration::ZERO, &rules));
        assert!(warn_is_lively(
            &at_risk,
            warn - Duration::from_millis(1),
            &rules
        ));
        assert!(!warn_is_lively(&at_risk, warn, &rules));
        // No streak to lose, or another phase: nothing to hop about.
        assert!(!warn_is_lively(
            &playing(0, StreakPhase::AtRisk),
            Duration::ZERO,
            &rules
        ));
        assert!(!warn_is_lively(
            &playing(60_000, StreakPhase::Away),
            Duration::ZERO,
            &rules
        ));
    }

    #[test]
    fn a_warning_frozen_by_a_locked_screen_ends_up_at_the_calm_frame_rate() {
        // The meter pauses while the screen is locked: `away_ms` stops, the
        // phase stays `AtRisk` for as long as the lock lasts. Hours in, the
        // visible window must not still ask for fast frames, and a hidden
        // one must be back at the slow interval.
        let rules = Rules::default();
        let at_risk = playing(60_000, StreakPhase::AtRisk);
        let hours = Duration::from_secs(8 * 3600);
        let frozen_visible = WakeInputs {
            animating: warn_is_lively(&at_risk, hours, &rules),
            ..quiet(true, true)
        };
        assert_eq!(next_wake(&frozen_visible), Some(CALM_FRAME));
        let frozen_hidden = WakeInputs {
            streak_running_down: streak_running_down(&at_risk, hours, &rules),
            ..quiet(false, true)
        };
        assert_eq!(next_wake(&frozen_hidden), Some(TRAY_REFRESH));
        // While it is real, both still hurry.
        let fresh = WakeInputs {
            animating: warn_is_lively(&at_risk, Duration::from_secs(5), &rules),
            ..quiet(true, true)
        };
        assert_eq!(next_wake(&fresh), Some(ACTIVE_FRAME));
        let fresh_hidden = WakeInputs {
            streak_running_down: streak_running_down(&at_risk, Duration::from_secs(5), &rules),
            ..quiet(false, true)
        };
        assert_eq!(next_wake(&fresh_hidden), Some(STREAK_REFRESH));
    }

    #[test]
    fn the_fast_polling_covers_counting_and_at_risk_but_not_a_longer_freeze() {
        let rules = Rules::default();
        let counting = playing(60_000, StreakPhase::Counting);
        let break_ms = Duration::from_millis(rules.streak_break_ms);
        // Counting lasts less than the break time, at risk a minute more.
        assert!(streak_running_down(
            &counting,
            break_ms - Duration::from_millis(1),
            &rules
        ));
        assert!(!streak_running_down(&counting, break_ms, &rules));
    }

    #[test]
    fn the_phase_clock_restarts_on_a_change_only() {
        let t0 = Instant::now();
        let mut clock = PhaseClock::new(StreakPhase::Steady, t0);
        let later = t0 + Duration::from_secs(40);
        clock.observe(StreakPhase::Steady, later);
        assert_eq!(clock.age(later), Duration::from_secs(40));
        clock.observe(StreakPhase::Counting, later);
        assert_eq!(clock.age(later), Duration::ZERO);
        let after = later + Duration::from_secs(7);
        clock.observe(StreakPhase::Counting, after);
        assert_eq!(clock.age(after), Duration::from_secs(7));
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
    fn the_update_check_choice_is_written_to_settings_json() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("settings.json");
        save_update_check(&path, false).expect("save off");
        let mut store = SettingsStore::new(&path);
        let loaded = store.load(0, SettingsFile::default).expect("load");
        assert!(!loaded.document.update_check_enabled);
        save_update_check(&path, true).expect("save on");
        let loaded = store.load(0, SettingsFile::default).expect("load");
        assert!(loaded.document.update_check_enabled);
    }

    #[test]
    fn switching_checks_on_from_the_menu_replaces_a_damaged_settings_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let paths = crate::paths::DataPaths::new(dir.path());
        let path = paths.settings_file();
        // The user had switched checks off, then the file got damaged.
        save_update_check(&path, false).expect("save off");
        std::fs::write(&path, b"{ not json").expect("damage");
        assert!(!crate::settings::read_update_check_setting(&paths).allows_checks());

        // Switching on from the menu keeps the damaged file and writes a
        // fresh, valid one.
        save_update_check(&path, true).expect("save on");
        assert!(crate::settings::read_update_check_setting(&paths).allows_checks());
        let kept: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .filter(|name| name.starts_with("settings.json.corrupt-"))
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        let mut store = SettingsStore::new(&path);
        let loaded = store.load(0, SettingsFile::default).expect("load");
        assert_eq!(loaded.source, LoadSource::Primary);
        assert!(loaded.document.update_check_enabled);

        // And off again afterwards sticks.
        save_update_check(&path, false).expect("save off");
        assert!(!crate::settings::read_update_check_setting(&paths).allows_checks());
    }

    #[test]
    fn a_settings_file_from_a_newer_version_is_never_overwritten() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("settings.json");
        let newer = r#"{"schema_version": 99, "update_check_enabled": false}"#;
        std::fs::write(&path, newer).expect("write");
        assert_eq!(
            save_update_check(&path, true),
            Err(SettingsSaveError::Newer)
        );
        assert_eq!(std::fs::read_to_string(&path).expect("read"), newer);
    }

    #[test]
    fn install_failures_are_explained_without_claiming_tampering() {
        assert!(install_failure_text(&failed("not_writable")).contains("elle kurun"));
        assert!(install_failure_text(&failed("download_failed")).contains("indirilemedi"));
        for code in ["hash_mismatch", "verify_failed", "signature_invalid"] {
            let text = install_failure_text(&failed(code));
            assert!(!text.to_lowercase().contains("bozuk"), "{code}: {text}");
            assert!(!text.to_lowercase().contains("sahte"), "{code}: {text}");
        }
        // The updater may have moved on to a new check already.
        assert!(install_failure_text(&UpdateState::Checking).contains("kurulamadı"));
    }

    fn failed(code: &'static str) -> UpdateState {
        UpdateState::Failed {
            reason: crate::update::UpdateFailure::new(code, "details"),
        }
    }

    fn available() -> UpdateState {
        UpdateState::Available {
            version: "1.2.3".to_owned(),
        }
    }

    #[test]
    fn a_failure_between_two_frames_is_still_reported() {
        // Asked from `Available`; the UI's next look finds `Failed` without
        // ever having seen `Downloading`.
        let t0 = Instant::now();
        let mut attempt = InstallAttempt::new(available(), t0);
        match attempt.judge(&failed("not_writable"), t0) {
            AttemptStatus::Failed(text) => assert!(text.contains("elle kurun"), "{text}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_failure_that_is_over_by_the_next_check_is_reported_too() {
        let t0 = Instant::now();
        for state in [UpdateState::Checking, UpdateState::UpToDate] {
            let mut attempt = InstallAttempt::new(available(), t0);
            assert!(
                matches!(attempt.judge(&state, t0), AttemptStatus::Failed(_)),
                "{state:?}"
            );
        }
    }

    #[test]
    fn a_failure_back_into_the_same_state_is_reported_after_the_grace_period() {
        let t0 = Instant::now();
        let mut attempt = InstallAttempt::new(available(), t0);
        assert_eq!(attempt.judge(&available(), t0), AttemptStatus::Pending);
        assert!(attempt.grace_left(t0) > Duration::ZERO);
        let later = t0 + ATTEMPT_GRACE;
        assert!(matches!(
            attempt.judge(&available(), later),
            AttemptStatus::Failed(_)
        ));
    }

    #[test]
    fn an_old_failure_is_not_reported_as_the_result_of_a_new_request() {
        // A retry asked from `Failed`: the same `Failed` is still showing
        // until the updater takes the request up.
        let t0 = Instant::now();
        let mut attempt = InstallAttempt::new(failed("hash_mismatch"), t0);
        assert_eq!(
            attempt.judge(&failed("hash_mismatch"), t0),
            AttemptStatus::Pending
        );
        assert_eq!(
            attempt.judge(&UpdateState::Downloading, t0),
            AttemptStatus::Pending
        );
        // Back to the same state after a download that was seen: a failure.
        assert!(matches!(
            attempt.judge(&failed("hash_mismatch"), t0),
            AttemptStatus::Failed(_)
        ));
    }

    #[test]
    fn a_restart_or_switching_checks_off_ends_the_attempt_quietly() {
        let t0 = Instant::now();
        let mut attempt = InstallAttempt::new(available(), t0);
        assert_eq!(
            attempt.judge(&UpdateState::ReadyToRestart, t0),
            AttemptStatus::Restarting
        );
        assert_eq!(
            attempt.judge(&UpdateState::Disabled, t0),
            AttemptStatus::Dropped
        );
    }

    #[test]
    fn only_failures_after_which_the_updater_keeps_the_release_are_retryable() {
        for code in [
            "hash_mismatch",
            "verify_failed",
            "archive_invalid",
            "archive_incomplete",
            "install_failed",
        ] {
            assert!(is_retryable(code), "{code}");
        }
        // The updater forgets the release after a failed download and the
        // check's own failures leave none: another try would do nothing.
        for code in [
            "download_failed",
            "download_too_large",
            "signature_invalid",
            "manifest_invalid",
            "no_archive_for_platform",
            "bad_current_version",
            "not_writable",
            "unsupported_install_location",
            "restore_failed",
        ] {
            assert!(!is_retryable(code), "{code}");
        }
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
