//! The card under the pet (level, points, the three need bars), the warning
//! line and the toast above the pet's head.
//!
//! All of it only reads a [`Snapshot`]; the numbers come from the engine and
//! nothing is recomputed here beyond turning them into bar fractions.

use eframe::egui::{
    self, Align2, Color32, FontId, Frame, Label, Margin, Pos2, Rect, RichText, Role, Sense, Stroke,
    StrokeKind, Ui, Vec2, WidgetInfo,
};

use super::theme;
use crate::engine::Snapshot;
use crate::store::LoadSource;
use pet_core::StreakStatus;
use pet_sources::ActivityStatus;

const ROW_HEIGHT: f32 = 18.0;
const LABEL_WIDTH: f32 = 66.0;
/// Space kept free for the value column at least (a three digit need).
const MIN_VALUE_WIDTH: f32 = 34.0;
/// Gap between a bar and the value written next to it.
const VALUE_GAP: f32 = 8.0;
/// A bar never gets narrower than this, however long the value text is.
const MIN_TRACK_WIDTH: f32 = 24.0;
const BAR_HEIGHT: f32 = 10.0;
const LABEL_FONT: f32 = 13.0;

/// A need below this share of its maximum turns the bar red.
const LOW_SHARE: f32 = 0.25;
/// A need below this share (and not low) turns the bar amber.
const MID_SHARE: f32 = 0.5;

/// Headline of the locked-game notice.
pub const LOCKED_TITLE: &str = "Oyun kapalı";
/// Why the game is closed, and what to do.
pub const LOCKED_REASON: &str = "Kayıt daha yeni bir sürümle yazılmış. Uygulamayı güncelleyin.";
/// What the app does meanwhile.
pub const LOCKED_DETAIL: &str = "Kayda dokunulmaz, puan kazanılmaz.";

/// `pet.json` was written by a newer version of the app: its values cannot be
/// read here and are never overwritten, so the game stays closed. The engine's
/// in-memory pet is a fresh default then and must not be shown as if it were
/// the player's. (A newer `cursors.json` alone does not close the game.)
pub fn is_game_locked(snapshot: &Snapshot) -> bool {
    matches!(snapshot.storage.pet_load, LoadSource::FutureVersion { .. })
}

/// Something wrong that stays on screen while it is true.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Warning {
    /// The engine thread is gone; nothing updates or saves any more.
    EngineStopped,
    /// A save file is from a newer version: nothing is saved or scanned.
    ReadOnly,
    /// The last save failed; it is retried.
    SaveFailed,
    /// The OS idle time cannot be read, so activity earns nothing.
    ActivityUnavailable,
}

impl Warning {
    /// The most important warning for this snapshot, if any.
    pub fn of(snapshot: &Snapshot, engine_stopped: bool) -> Option<Self> {
        if engine_stopped {
            Some(Self::EngineStopped)
        } else if snapshot.storage.read_only {
            Some(Self::ReadOnly)
        } else if snapshot.storage.last_save_error.is_some() {
            Some(Self::SaveFailed)
        } else if snapshot.activity == ActivityStatus::Unavailable {
            Some(Self::ActivityUnavailable)
        } else {
            None
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::EngineStopped => "Oyun motoru durdu",
            Self::ReadOnly => "Kayıt salt okunur (yeni sürüm)",
            Self::SaveFailed => "Kayıt yazılamadı, tekrar denenecek",
            Self::ActivityUnavailable => "Aktivite ölçülemiyor",
        }
    }

    fn colour(self) -> Color32 {
        match self {
            Self::ActivityUnavailable => theme::WARN,
            _ => theme::BAD,
        }
    }
}

/// The three needs, in display order.
fn needs(snapshot: &Snapshot) -> [(&'static str, u32); 3] {
    [
        ("Tokluk", snapshot.hunger),
        ("Mutluluk", snapshot.happiness),
        ("Enerji", snapshot.energy),
    ]
}

/// The streak multiplier as written in the card: `×1`, `×1,25`, `×1,5`, `×2`
/// (a comma, the shortest exact decimal).
fn multiplier_text(bonus_percent: u32) -> String {
    let hundredths = 100 + bonus_percent;
    let (whole, fraction) = (hundredths / 100, hundredths % 100);
    match fraction {
        0 => format!("×{whole}"),
        f if f % 10 == 0 => format!("×{whole},{}", f / 10),
        f => format!("×{whole},{f:02}"),
    }
}

/// How far the streak has come on its way to the next multiplier tier, as a
/// share of the bar. `streak_tiers` are the rules' `(streak_ms, bonus_percent)`
/// pairs; the tier the streak stands in starts at the highest threshold it has
/// reached (zero before the first one). At the top tier the bar is full.
fn tier_progress(streak: &StreakStatus, streak_tiers: &[(u64, u32)]) -> f32 {
    let Some(next) = streak.next_tier_ms else {
        return if streak.bonus_percent > 0 { 1.0 } else { 0.0 };
    };
    let floor = streak_tiers
        .iter()
        .map(|(threshold, _)| *threshold)
        .filter(|threshold| *threshold <= streak.streak_ms)
        .max()
        .unwrap_or(0);
    let span = next.saturating_sub(floor).max(1);
    let into = streak.streak_ms.saturating_sub(floor);
    (into as f32 / span as f32).clamp(0.0, 1.0)
}

/// Draws the card into `ui` (which the caller has confined to the card's
/// rectangle). While the game is locked it shows a notice instead of any
/// value. `streak_tiers` are the rules' multiplier tiers, only read to place
/// the streak bar between two of them.
pub fn card(
    ui: &mut Ui,
    snapshot: &Snapshot,
    need_max: u32,
    streak_tiers: &[(u64, u32)],
    warning: Option<Warning>,
) {
    if is_game_locked(snapshot) {
        locked_card(ui, warning);
        return;
    }
    Frame::new()
        .fill(theme::CARD)
        .stroke(Stroke::new(1.0, theme::CARD_EDGE))
        .corner_radius(12.0)
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(0.0, 4.0);
            let width = ui.available_width();

            // One value column for every bar, as wide as the longest value
            // (experience grows with the level), so bars stay aligned and no
            // text is ever painted under a bar.
            let level = snapshot.level;
            let experience = format!("{}/{}", level.xp_into_level, level.xp_for_next_level);
            let multiplier = multiplier_text(snapshot.streak.bonus_percent);
            let widest = needs(snapshot)
                .iter()
                .map(|(_, value)| value.to_string())
                .chain([experience.clone(), multiplier.clone()])
                .map(|text| text_width(ui, &text))
                .fold(MIN_VALUE_WIDTH, f32::max);
            let value_width = widest.min(width - LABEL_WIDTH - MIN_TRACK_WIDTH - VALUE_GAP);

            header(ui, width, snapshot);
            experience_row(ui, width, value_width, &experience, snapshot);
            for (label, value) in needs(snapshot) {
                need_row(ui, width, value_width, label, value, need_max);
            }
            streak_row(ui, width, value_width, &multiplier, snapshot, streak_tiers);
            if let Some(warning) = warning {
                warning_row(ui, width, warning);
            }
        });
}

/// The notice shown in place of the card while the save file is from a newer
/// version. No level, points or need is drawn: they would be made up.
fn locked_card(ui: &mut Ui, warning: Option<Warning>) {
    Frame::new()
        .fill(theme::CARD)
        .stroke(Stroke::new(1.0, theme::CARD_EDGE))
        .corner_radius(12.0)
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(0.0, 4.0);
            ui.set_width(ui.available_width());
            ui.add(Label::new(
                RichText::new(LOCKED_TITLE)
                    .size(15.0)
                    .strong()
                    .color(theme::BAD),
            ));
            ui.add(Label::new(
                RichText::new(LOCKED_REASON)
                    .size(LABEL_FONT)
                    .color(theme::TEXT),
            ));
            ui.add(Label::new(
                RichText::new(LOCKED_DETAIL)
                    .size(LABEL_FONT)
                    .color(theme::TEXT_DIM),
            ));
            // Nothing is saved or scanned while the file is locked, so the
            // other warnings are moot; a stopped engine still matters.
            if warning == Some(Warning::EngineStopped) {
                warning_row(ui, ui.available_width(), Warning::EngineStopped);
            }
        });
}

fn text_width(ui: &Ui, text: &str) -> f32 {
    ui.painter()
        .layout_no_wrap(
            text.to_owned(),
            FontId::proportional(LABEL_FONT),
            theme::TEXT,
        )
        .size()
        .x
}

fn header(ui: &mut Ui, width: f32, snapshot: &Snapshot) {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::hover());
    let level = format!("Seviye {}", snapshot.level.level);
    let points = format!("{} puan", snapshot.points);
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, format!("{level}, {points}")));
    let painter = ui.painter();
    painter.text(
        rect.left_center(),
        Align2::LEFT_CENTER,
        level,
        FontId::proportional(15.0),
        theme::TEXT,
    );
    painter.text(
        rect.right_center(),
        Align2::RIGHT_CENTER,
        points,
        FontId::proportional(15.0),
        theme::POINTS,
    );
}

fn experience_row(ui: &mut Ui, width: f32, value_width: f32, value: &str, snapshot: &Snapshot) {
    let level = snapshot.level;
    let share = if level.xp_for_next_level == 0 {
        0.0
    } else {
        level.xp_into_level as f32 / level.xp_for_next_level as f32
    };
    let bar = BarRow {
        width,
        value_width,
        label: "Deneyim",
        share,
        fill: theme::XP,
        value,
    };
    bar_row(ui, bar, || {
        format!(
            "Deneyim {} / {}",
            level.xp_into_level, level.xp_for_next_level
        )
    });
}

fn need_row(
    ui: &mut Ui,
    width: f32,
    value_width: f32,
    label: &'static str,
    value: u32,
    need_max: u32,
) {
    let max = need_max.max(1);
    let share = (value as f32 / max as f32).clamp(0.0, 1.0);
    let colour = if share < LOW_SHARE {
        theme::BAD
    } else if share < MID_SHARE {
        theme::WARN
    } else {
        theme::GOOD
    };
    let bar = BarRow {
        width,
        value_width,
        label,
        share,
        fill: colour,
        value: &value.to_string(),
    };
    bar_row(ui, bar, || format!("{label}: {value} / {max}"));
}

fn streak_row(
    ui: &mut Ui,
    width: f32,
    value_width: f32,
    value: &str,
    snapshot: &Snapshot,
    streak_tiers: &[(u64, u32)],
) {
    let streak = snapshot.streak;
    let bar = BarRow {
        width,
        value_width,
        label: "Seri",
        share: tier_progress(&streak, streak_tiers),
        fill: theme::POINTS,
        value,
    };
    bar_row(ui, bar, || {
        let minutes = streak.streak_ms / 60_000;
        let tier = if streak.next_tier_ms.is_none() && streak.bonus_percent > 0 {
            "en üst kademe"
        } else {
            "sonraki kademeye ilerleme"
        };
        format!("Seri: {minutes} dakika, çarpan {value}, {tier}")
    });
}

struct BarRow<'a> {
    width: f32,
    /// Width of the value column, shared by every row.
    value_width: f32,
    label: &'a str,
    share: f32,
    fill: Color32,
    value: &'a str,
}

/// One row: label, bar, value. The value is also written out, so the bar's
/// colour is never the only carrier of the information.
fn bar_row(ui: &mut Ui, row: BarRow<'_>, description: impl Fn() -> String) {
    let BarRow {
        width,
        value_width,
        label,
        share,
        fill,
        value,
    } = row;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, ROW_HEIGHT), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::ProgressIndicator, true, description()));
    let painter = ui.painter();
    let font = FontId::proportional(LABEL_FONT);
    painter.text(
        rect.left_center(),
        Align2::LEFT_CENTER,
        label,
        font.clone(),
        theme::TEXT_DIM,
    );
    painter.text(
        rect.right_center(),
        Align2::RIGHT_CENTER,
        value,
        font,
        theme::TEXT,
    );

    let track = Rect::from_min_max(
        Pos2::new(
            rect.left() + LABEL_WIDTH,
            rect.center().y - BAR_HEIGHT / 2.0,
        ),
        Pos2::new(
            rect.right() - value_width - VALUE_GAP,
            rect.center().y + BAR_HEIGHT / 2.0,
        ),
    );
    painter.rect_filled(track, BAR_HEIGHT / 2.0, theme::TRACK);
    let filled = share.clamp(0.0, 1.0);
    if filled > 0.0 {
        // Never narrower than the corner radius, or the end would look square.
        let fill_width = (track.width() * filled).max(BAR_HEIGHT);
        let fill_rect = Rect::from_min_size(track.min, Vec2::new(fill_width, track.height()));
        painter.rect_filled(fill_rect, BAR_HEIGHT / 2.0, fill);
    }
    painter.rect_stroke(
        track,
        BAR_HEIGHT / 2.0,
        Stroke::new(1.0, theme::CARD_EDGE),
        StrokeKind::Inside,
    );
}

fn warning_row(ui: &mut Ui, width: f32, warning: Warning) {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 16.0), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, warning.text()));
    ui.painter().text(
        rect.left_center(),
        Align2::LEFT_CENTER,
        format!("! {}", warning.text()),
        FontId::proportional(12.0),
        warning.colour(),
    );
}

// ---------------------------------------------------------------------------
// Toast
// ---------------------------------------------------------------------------

/// How a toast looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Good,
    Bad,
}

/// A short message above the pet's head.
pub fn toast(painter: &egui::Painter, stage: Rect, text: &str, kind: ToastKind) {
    let colour = match kind {
        ToastKind::Info => theme::TEXT,
        ToastKind::Good => theme::GOOD,
        ToastKind::Bad => theme::BAD,
    };
    let max_width = stage.width() - 24.0;
    let galley = painter.layout(
        text.to_owned(),
        FontId::proportional(13.0),
        colour,
        max_width,
    );
    let size = galley.size() + Vec2::new(20.0, 12.0);
    let rect = Rect::from_center_size(
        Pos2::new(stage.center().x, stage.top() + 8.0 + size.y / 2.0),
        size,
    );
    painter.rect_filled(rect, 10.0, theme::CARD);
    painter.rect_stroke(
        rect,
        10.0,
        Stroke::new(1.0, theme::CARD_EDGE),
        StrokeKind::Inside,
    );
    painter.galley(rect.min + Vec2::new(10.0, 6.0), galley, colour);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::StorageStatus;
    use pet_core::{LevelProgress, Mood, StreakPhase};

    /// The rules' multiplier tiers, never a copy of their numbers.
    fn tiers() -> Vec<(u64, u32)> {
        pet_core::Rules::default().streak_tiers
    }

    fn streak(streak_ms: u64, bonus_percent: u32, next_tier_ms: Option<u64>) -> StreakStatus {
        StreakStatus {
            streak_ms,
            bonus_percent,
            next_tier_ms,
            phase: StreakPhase::Steady,
        }
    }

    fn snapshot(pet_load: LoadSource, cursors_load: LoadSource, read_only: bool) -> Snapshot {
        Snapshot {
            revision: 1,
            at_ms: 0,
            hunger: 83,
            happiness: 64,
            energy: 42,
            mood: Mood::Content,
            points: 7_731,
            xp: 4_321,
            level: LevelProgress {
                level: 12,
                xp_into_level: 21,
                xp_for_next_level: 300,
            },
            streak: pet_core::StreakStatus {
                streak_ms: 0,
                bonus_percent: 0,
                next_tier_ms: None,
                phase: pet_core::StreakPhase::Steady,
            },
            window_position: None,
            activity: ActivityStatus::Active,
            idle_kind: None,
            providers: Vec::new(),
            last_action: None,
            storage: StorageStatus {
                pet_load,
                cursors_load,
                read_only,
                last_save_error: None,
                last_saved_at_ms: None,
            },
        }
    }

    /// Every piece of text the card paints, run through a headless egui frame.
    fn painted_text(snapshot: &Snapshot, warning: Option<Warning>) -> Vec<String> {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            card(ui, snapshot, 100, &tiers(), warning);
        });
        // Nothing renders these; dropping them unhandled would panic.
        output.textures_delta.clear();
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn only_a_newer_pet_file_locks_the_game() {
        let future = LoadSource::FutureVersion { found: 9 };
        assert!(is_game_locked(&snapshot(
            future.clone(),
            LoadSource::Primary,
            true
        )));
        // A newer cursors file alone keeps the game open (read-only warning).
        assert!(!is_game_locked(&snapshot(
            LoadSource::Primary,
            future,
            true
        )));
        assert!(!is_game_locked(&snapshot(
            LoadSource::Missing,
            LoadSource::Missing,
            false
        )));
        assert!(!is_game_locked(&snapshot(
            LoadSource::Reset {
                reason: "x".into(),
                corrupt_copy: None
            },
            LoadSource::Primary,
            false
        )));
    }

    #[test]
    fn a_normal_card_shows_the_values() {
        let snapshot = snapshot(LoadSource::Primary, LoadSource::Primary, false);
        let text = painted_text(&snapshot, None).join("\n");
        assert!(text.contains("Seviye 12"), "{text}");
        assert!(text.contains("7731 puan"), "{text}");
        assert!(text.contains("Tokluk"), "{text}");
    }

    #[test]
    fn a_locked_card_shows_the_notice_and_none_of_the_values() {
        let snapshot = snapshot(
            LoadSource::FutureVersion { found: 9 },
            LoadSource::Primary,
            true,
        );
        // The read-only warning would be redundant next to the notice.
        let text = painted_text(&snapshot, Some(Warning::ReadOnly)).join("\n");
        assert!(text.contains(LOCKED_TITLE), "{text}");
        assert!(text.contains(LOCKED_REASON), "{text}");
        for hidden in [
            "Seviye", "Tokluk", "Mutluluk", "Enerji", "Deneyim", "7731", "83", "64", "42",
        ] {
            assert!(!text.contains(hidden), "{hidden:?} is painted: {text}");
        }
        assert!(!text.contains(Warning::ReadOnly.text()), "{text}");
    }

    #[test]
    fn a_locked_card_still_reports_a_stopped_engine() {
        let snapshot = snapshot(
            LoadSource::FutureVersion { found: 9 },
            LoadSource::Primary,
            true,
        );
        let text = painted_text(&snapshot, Some(Warning::EngineStopped)).join("\n");
        assert!(text.contains(Warning::EngineStopped.text()), "{text}");
    }

    #[test]
    fn a_normal_card_shows_the_streak_row_and_its_multiplier() {
        let mut snapshot = snapshot(LoadSource::Primary, LoadSource::Primary, false);
        snapshot.streak = streak(1_800_000, 50, Some(3_600_000));
        let text = painted_text(&snapshot, None);
        assert!(text.iter().any(|line| line == "Seri"), "{text:?}");
        assert!(text.iter().any(|line| line == "×1,5"), "{text:?}");
    }

    #[test]
    fn a_locked_card_paints_no_streak() {
        let mut snapshot = snapshot(
            LoadSource::FutureVersion { found: 9 },
            LoadSource::Primary,
            true,
        );
        snapshot.streak = streak(1_800_000, 50, Some(3_600_000));
        let text = painted_text(&snapshot, None).join("\n");
        assert!(!text.contains("Seri"), "{text}");
        assert!(!text.contains('×'), "{text}");
    }

    #[test]
    fn the_multiplier_is_written_with_a_comma_and_no_trailing_zeros() {
        assert_eq!(multiplier_text(0), "×1");
        assert_eq!(multiplier_text(25), "×1,25");
        assert_eq!(multiplier_text(50), "×1,5");
        assert_eq!(multiplier_text(5), "×1,05");
        assert_eq!(multiplier_text(100), "×2");
        assert_eq!(multiplier_text(150), "×2,5");
    }

    #[test]
    fn the_bar_runs_from_the_tier_the_streak_stands_in_to_the_next_one() {
        let tiers = tiers();
        let (first, second) = (tiers[0], tiers[1]);
        // Before the first tier: from zero.
        let before = tier_progress(&streak(first.0 / 2, 0, Some(first.0)), &tiers);
        assert!((before - 0.5).abs() < 1e-6, "{before}");
        // Exactly on a tier: the new span starts empty.
        let on = tier_progress(&streak(first.0, first.1, Some(second.0)), &tiers);
        assert!(on.abs() < 1e-6, "{on}");
        // Halfway between the first and the second tier.
        let halfway = first.0 + (second.0 - first.0) / 2;
        let mid = tier_progress(&streak(halfway, first.1, Some(second.0)), &tiers);
        assert!((mid - 0.5).abs() < 1e-6, "{mid}");
        // Nothing yet.
        assert_eq!(tier_progress(&streak(0, 0, Some(first.0)), &tiers), 0.0);
    }

    #[test]
    fn the_bar_is_full_at_the_top_tier_and_empty_without_tiers() {
        let top = *tiers().last().expect("the default rules have tiers");
        assert_eq!(
            tier_progress(&streak(top.0 * 2, top.1, None), &tiers()),
            1.0
        );
        assert_eq!(tier_progress(&streak(60_000, 0, None), &[]), 0.0);
    }

    #[test]
    fn the_card_fits_the_window_with_every_row_and_a_warning() {
        let snapshot = snapshot(LoadSource::Primary, LoadSource::Primary, false);
        let ctx = egui::Context::default();
        let mut height = 0.0;
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            card(ui, &snapshot, 100, &tiers(), Some(Warning::SaveFailed));
            height = ui.min_rect().height();
        });
        output.textures_delta.clear();
        let room = super::super::window::WINDOW_SIZE.y - super::super::STAGE_HEIGHT - 8.0;
        assert!(height <= room, "the card is {height} tall, room is {room}");
    }
}
