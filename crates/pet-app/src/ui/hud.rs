//! The card under the pet (level, points, the three need bars), the warning
//! line and the toast above the pet's head.
//!
//! All of it only reads a [`Snapshot`]; the numbers come from the engine and
//! nothing is recomputed here beyond turning them into bar fractions.

use eframe::egui::{
    self, Align2, Color32, FontId, Frame, Margin, Pos2, Rect, Role, Sense, Stroke, StrokeKind, Ui,
    Vec2, WidgetInfo,
};

use super::theme;
use crate::engine::Snapshot;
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

/// Draws the card into `ui` (which the caller has confined to the card's
/// rectangle).
pub fn card(ui: &mut Ui, snapshot: &Snapshot, need_max: u32, warning: Option<Warning>) {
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
            let widest = needs(snapshot)
                .iter()
                .map(|(_, value)| value.to_string())
                .chain(std::iter::once(experience.clone()))
                .map(|text| text_width(ui, &text))
                .fold(MIN_VALUE_WIDTH, f32::max);
            let value_width = widest.min(width - LABEL_WIDTH - MIN_TRACK_WIDTH - VALUE_GAP);

            header(ui, width, snapshot);
            experience_row(ui, width, value_width, &experience, snapshot);
            for (label, value) in needs(snapshot) {
                need_row(ui, width, value_width, label, value, need_max);
            }
            if let Some(warning) = warning {
                warning_row(ui, width, warning);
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
