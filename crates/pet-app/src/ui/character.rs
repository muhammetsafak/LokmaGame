//! The pet, drawn with egui shapes (no image files).
//!
//! Everything here is a pure function of the snapshot, the clock and the
//! running reaction: the face follows the pet's needs, the body breathes, and a
//! care action plays a short reaction. Nothing is decided here that the game
//! rules own; the thresholds are about what the face looks like.

use std::f32::consts::{PI, TAU};

use eframe::egui::{Align2, Color32, FontId, Painter, Pos2, Rect, Shape, Stroke, Vec2};

use super::theme;
use crate::engine::{CareAction, Snapshot};
use pet_core::Mood;

/// A need below this share of the maximum makes the pet look uneasy.
const LOW_NEED_FRACTION: f32 = 0.25;
/// All needs at or above this share make the pet look cheerful.
const HIGH_NEED_FRACTION: f32 = 0.70;

/// How long a reaction plays, in seconds.
pub const REACTION_SECONDS: f32 = 1.4;

/// What the face shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expression {
    /// Every need is comfortably full.
    Happy,
    /// Nothing wrong.
    Calm,
    /// Hunger or happiness is low.
    Worried,
    /// Energy is low.
    Sleepy,
    /// A need is empty (the game's sad mood).
    Sad,
}

impl Expression {
    pub fn of(snapshot: &Snapshot, need_max: u32) -> Self {
        if snapshot.mood == Mood::Sad {
            return Self::Sad;
        }
        let max = need_max.max(1) as f32;
        let low = max * LOW_NEED_FRACTION;
        let high = max * HIGH_NEED_FRACTION;
        let (hunger, happiness, energy) = (
            snapshot.hunger as f32,
            snapshot.happiness as f32,
            snapshot.energy as f32,
        );
        // The lowest low need decides which worry the face shows.
        let lowest = hunger.min(happiness).min(energy);
        if lowest < low {
            return if energy <= hunger && energy <= happiness {
                Self::Sleepy
            } else {
                Self::Worried
            };
        }
        if lowest >= high {
            Self::Happy
        } else {
            Self::Calm
        }
    }

    /// Short Turkish description of the pet's state, used in the widget label
    /// (`WidgetInfo`). It only reaches assistive technology if egui's `accesskit`
    /// feature is enabled, which it is not (see `Cargo.toml`).
    pub fn describe(self) -> &'static str {
        match self {
            Self::Happy => "Mutlu",
            Self::Calm => "Sakin",
            Self::Worried => "Endişeli",
            Self::Sleepy => "Uykulu",
            Self::Sad => "Üzgün",
        }
    }
}

/// A short animation after something happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reaction {
    /// Being fed: chewing.
    Eat,
    /// Playing: hopping.
    Play,
    /// Resting: eyes shut, snoring.
    Rest,
    /// A care action was refused: a shake of the head.
    Refuse,
}

impl Reaction {
    pub fn of_care(action: CareAction) -> Self {
        match action {
            CareAction::Feed => Self::Eat,
            CareAction::Play => Self::Play,
            CareAction::Rest => Self::Rest,
        }
    }
}

/// What to draw this frame.
#[derive(Debug, Clone, Copy)]
pub struct Look {
    pub expression: Expression,
    /// The care reaction and how many seconds it has been playing.
    pub reaction: Option<(Reaction, f32)>,
    /// Seconds since the level-up started, while its sparkles play.
    pub sparkles: Option<f32>,
}

/// Draws the pet into `stage` at time `time` (seconds).
pub fn paint(painter: &Painter, stage: Rect, time: f64, look: &Look) {
    let expression = look.expression;
    let reaction = look.reaction.map(|(reaction, _)| reaction);
    let progress = look.reaction.map_or(0.0, |(_, seconds)| {
        (seconds / REACTION_SECONDS).clamp(0.0, 1.0)
    });
    let seconds = look.reaction.map_or(0.0, |(_, seconds)| seconds);

    // Breathing: slower and shallower when the pet feels bad or rests.
    let (period, depth) = match (expression, reaction) {
        (_, Some(Reaction::Rest)) | (Expression::Sleepy, _) => (6.0, 0.06),
        (Expression::Sad, _) => (5.0, 0.025),
        _ => (4.0, 0.05),
    };
    let breath = ((time as f32 * TAU / period).sin() * 0.5 + 0.5).clamp(0.0, 1.0);

    let centre_x = stage.center().x;
    let ground = stage.top() + 160.0;

    // Per-reaction body motion.
    let mut hop = 0.0;
    let mut shake = 0.0;
    let mut squash = 0.0;
    match reaction {
        Some(Reaction::Play) => {
            hop = (progress * PI * 3.0).sin().abs() * 20.0 * (1.0 - progress * 0.3)
        }
        Some(Reaction::Refuse) => shake = (progress * PI * 6.0).sin() * 6.0 * (1.0 - progress),
        Some(Reaction::Eat) => squash = (seconds * TAU * 2.5).sin() * 0.03,
        _ => {}
    }

    let rx = 54.0 * (1.0 - 0.015 * breath) * (1.0 + squash);
    let ry = 46.0 * (1.0 + depth * breath) * (1.0 - squash);
    let feet = 6.0;
    let bottom = ground - feet - hop;
    let centre = Pos2::new(centre_x + shake, bottom - ry);

    let sad = expression == Expression::Sad;
    let body = if sad { theme::BODY_SAD } else { theme::BODY };
    let shade = if sad {
        theme::BODY_SAD_SHADE
    } else {
        theme::BODY_SHADE
    };
    let outline = Stroke::new(2.5, shade);

    // Shadow on the ground; smaller and lighter while the pet is in the air.
    let air = (hop / 20.0).clamp(0.0, 1.0);
    painter.add(Shape::ellipse_filled(
        Pos2::new(centre_x + shake, ground),
        Vec2::new(rx * (0.85 - 0.2 * air), 7.0 - 2.0 * air),
        Color32::from_black_alpha((70.0 - 35.0 * air) as u8),
    ));

    // Ears.
    for side in [-1.0, 1.0] {
        let ear = Pos2::new(centre.x + side * rx * 0.62, centre.y - ry * 0.78);
        painter.add(Shape::circle_filled(ear, 15.0, body));
        painter.add(Shape::circle_stroke(ear, 15.0, outline));
        painter.add(Shape::circle_filled(
            ear + Vec2::new(0.0, 1.5),
            7.5,
            theme::INNER_EAR,
        ));
    }

    // Feet.
    for side in [-1.0, 1.0] {
        let foot = Pos2::new(centre.x + side * rx * 0.42, bottom);
        painter.add(Shape::ellipse_filled(foot, Vec2::new(14.0, 7.0), shade));
    }

    // Body and belly.
    painter.add(Shape::ellipse_filled(centre, Vec2::new(rx, ry), body));
    painter.add(Shape::ellipse_filled(
        centre + Vec2::new(0.0, ry * 0.38),
        Vec2::new(rx * 0.55, ry * 0.5),
        theme::BELLY,
    ));
    painter.add(Shape::ellipse_stroke(centre, Vec2::new(rx, ry), outline));

    // Cheeks.
    if !sad {
        for side in [-1.0, 1.0] {
            painter.add(Shape::ellipse_filled(
                centre + Vec2::new(side * rx * 0.6, ry * 0.18),
                Vec2::new(8.0, 5.0),
                theme::CHEEK,
            ));
        }
    }

    paint_face(painter, centre, rx, ry, time, look, seconds);

    if let Some(seconds) = look.sparkles {
        paint_sparkles(painter, centre, rx, ry, seconds);
    }
    if reaction == Some(Reaction::Rest) || (expression == Expression::Sleepy && reaction.is_none())
    {
        paint_zzz(painter, centre, rx, ry, time);
    }
}

fn paint_face(
    painter: &Painter,
    centre: Pos2,
    rx: f32,
    ry: f32,
    time: f64,
    look: &Look,
    seconds: f32,
) {
    let ink = Stroke::new(2.5, theme::INK);
    let reaction = look.reaction.map(|(reaction, _)| reaction);
    let eye_y = centre.y - ry * 0.12;
    let eye_dx = rx * 0.38;
    let mouth = Pos2::new(centre.x, centre.y + ry * 0.34);

    // A blink every few seconds, slow enough to survive the idle frame rate.
    let blinking = (time % 4.6) < 0.5;

    #[derive(Clone, Copy, PartialEq)]
    enum Eyes {
        Open,
        Closed,
        Cheerful,
        Slits,
    }
    let eyes = match (reaction, look.expression) {
        (Some(Reaction::Rest), _) => Eyes::Closed,
        (Some(Reaction::Play | Reaction::Eat), _) => Eyes::Cheerful,
        (_, Expression::Sleepy) => Eyes::Slits,
        (_, Expression::Happy) if !blinking => Eyes::Cheerful,
        _ if blinking => Eyes::Closed,
        _ => Eyes::Open,
    };

    for side in [-1.0, 1.0] {
        let eye = Pos2::new(centre.x + side * eye_dx, eye_y);
        match eyes {
            Eyes::Open => {
                painter.add(Shape::ellipse_filled(eye, Vec2::new(5.5, 7.5), theme::INK));
                painter.add(Shape::circle_filled(
                    eye + Vec2::new(-1.6, -2.6),
                    2.0,
                    Color32::WHITE,
                ));
            }
            Eyes::Closed => {
                painter.add(arc(eye, 6.0, 3.0, ink));
            }
            Eyes::Cheerful => {
                painter.add(arc(eye, 6.0, -5.0, ink));
            }
            Eyes::Slits => {
                painter.add(Shape::ellipse_filled(eye, Vec2::new(5.5, 2.4), theme::INK));
            }
        }

        // Brows: raised inner ends read as worry or sorrow.
        let brow = match look.expression {
            Expression::Worried => Some(3.5),
            Expression::Sad => Some(6.0),
            _ => None,
        };
        if let Some(lift) = brow
            && eyes != Eyes::Closed
        {
            let outer = Pos2::new(eye.x + side * 7.0, eye.y - 12.0);
            let inner = Pos2::new(eye.x - side * 6.0, eye.y - 12.0 - lift);
            painter.line_segment([outer, inner], Stroke::new(2.2, theme::INK));
        }
    }

    // Tear for a sad pet.
    if look.expression == Expression::Sad {
        let drip = ((time as f32 * 0.8) % 1.0) * 10.0;
        painter.add(Shape::ellipse_filled(
            Pos2::new(centre.x - eye_dx - 2.0, eye_y + 11.0 + drip),
            Vec2::new(2.6, 3.8),
            theme::TEAR,
        ));
    }

    // Mouth.
    match (reaction, look.expression) {
        (Some(Reaction::Eat), _) => {
            let open = 2.5 + 4.5 * (seconds * TAU * 2.5).sin().abs();
            painter.add(Shape::ellipse_filled(
                mouth,
                Vec2::new(6.5, open),
                theme::INK,
            ));
        }
        (Some(Reaction::Refuse), _) => {
            painter.add(arc(mouth + Vec2::new(0.0, 3.0), 7.0, -4.0, ink));
        }
        (Some(Reaction::Play), _) | (_, Expression::Happy) => {
            painter.add(arc(mouth, 13.0, 8.0, ink));
        }
        (Some(Reaction::Rest), _) => {
            painter.add(Shape::ellipse_stroke(mouth, Vec2::new(3.5, 2.5), ink));
        }
        (_, Expression::Calm) => {
            painter.add(arc(mouth, 8.0, 4.0, ink));
        }
        (_, Expression::Worried) => {
            painter.add(wobble(mouth, 8.0, ink));
        }
        (_, Expression::Sleepy) => {
            painter.add(Shape::ellipse_stroke(mouth, Vec2::new(4.0, 3.0), ink));
        }
        (_, Expression::Sad) => {
            painter.add(arc(mouth + Vec2::new(0.0, 4.0), 8.0, -5.0, ink));
        }
    }
}

/// A parabola through `centre ± half_width`, bulging by `bulge` (positive
/// bends down like a smile, negative like a frown) at the middle.
fn arc(centre: Pos2, half_width: f32, bulge: f32, stroke: Stroke) -> Shape {
    const STEPS: usize = 12;
    let points = (0..=STEPS)
        .map(|step| {
            let t = step as f32 / STEPS as f32 * 2.0 - 1.0; // -1..=1
            Pos2::new(centre.x + t * half_width, centre.y + bulge * (1.0 - t * t))
        })
        .collect();
    Shape::line(points, stroke)
}

/// A small zig-zag, for an uneasy mouth.
fn wobble(centre: Pos2, half_width: f32, stroke: Stroke) -> Shape {
    const STEPS: usize = 6;
    let points = (0..=STEPS)
        .map(|step| {
            let t = step as f32 / STEPS as f32 * 2.0 - 1.0;
            let up = if step % 2 == 0 { -1.2 } else { 1.2 };
            Pos2::new(centre.x + t * half_width, centre.y + up)
        })
        .collect();
    Shape::line(points, stroke)
}

fn paint_sparkles(painter: &Painter, centre: Pos2, rx: f32, ry: f32, seconds: f32) {
    let fade = (1.0 - seconds / (REACTION_SECONDS * 1.6)).clamp(0.0, 1.0);
    if fade <= 0.0 {
        return;
    }
    let colour = theme::SPARKLE.gamma_multiply(fade);
    let spots = [
        (-1.0_f32, -0.9_f32, 0.0_f32),
        (1.1, -0.7, 0.3),
        (-0.8, 0.2, 0.6),
        (0.9, 0.5, 0.15),
    ];
    for (dx, dy, phase) in spots {
        let rise = seconds * 14.0;
        let pulse = ((seconds * 5.0 + phase * TAU).sin() * 0.5 + 0.5) * 3.0 + 4.0;
        let at = Pos2::new(centre.x + dx * (rx + 16.0), centre.y + dy * ry - rise * 0.5);
        let stroke = Stroke::new(2.0, colour);
        painter.line_segment(
            [at - Vec2::new(pulse, 0.0), at + Vec2::new(pulse, 0.0)],
            stroke,
        );
        painter.line_segment(
            [at - Vec2::new(0.0, pulse), at + Vec2::new(0.0, pulse)],
            stroke,
        );
        painter.circle_filled(at, 1.6, colour);
    }
}

fn paint_zzz(painter: &Painter, centre: Pos2, rx: f32, ry: f32, time: f64) {
    for index in 0..3 {
        let phase = ((time as f32 * 0.35) + index as f32 / 3.0) % 1.0;
        let at = Pos2::new(
            centre.x + rx * 0.7 + phase * 14.0,
            centre.y - ry * 0.8 - phase * 26.0,
        );
        let alpha = (1.0 - phase).clamp(0.0, 1.0);
        painter.text(
            at,
            Align2::CENTER_CENTER,
            "z",
            FontId::proportional(11.0 + phase * 7.0),
            theme::ZZZ.gamma_multiply(alpha),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{ProviderState, StorageStatus};
    use crate::store::LoadSource;
    use pet_core::LevelProgress;
    use pet_sources::ActivityStatus;

    fn snapshot(hunger: u32, happiness: u32, energy: u32, mood: Mood) -> Snapshot {
        Snapshot {
            revision: 1,
            at_ms: 0,
            hunger,
            happiness,
            energy,
            mood,
            points: 0,
            xp: 0,
            level: LevelProgress {
                level: 1,
                xp_into_level: 0,
                xp_for_next_level: 100,
            },
            window_position: None,
            activity: ActivityStatus::Active,
            idle_kind: None,
            providers: Vec::<ProviderState>::new(),
            last_action: None,
            storage: StorageStatus {
                pet_load: LoadSource::Missing,
                cursors_load: LoadSource::Missing,
                read_only: false,
                last_save_error: None,
                last_saved_at_ms: None,
            },
        }
    }

    #[test]
    fn a_full_pet_is_happy() {
        assert_eq!(
            Expression::of(&snapshot(100, 100, 100, Mood::Content), 100),
            Expression::Happy
        );
    }

    #[test]
    fn a_middling_pet_is_calm() {
        assert_eq!(
            Expression::of(&snapshot(60, 80, 90, Mood::Content), 100),
            Expression::Calm
        );
    }

    #[test]
    fn low_energy_makes_the_pet_sleepy_and_low_hunger_worried() {
        assert_eq!(
            Expression::of(&snapshot(80, 80, 20, Mood::Content), 100),
            Expression::Sleepy
        );
        assert_eq!(
            Expression::of(&snapshot(20, 80, 80, Mood::Content), 100),
            Expression::Worried
        );
        assert_eq!(
            Expression::of(&snapshot(80, 10, 20, Mood::Content), 100),
            Expression::Worried
        );
    }

    #[test]
    fn an_empty_need_is_sad_whatever_the_others_are() {
        assert_eq!(
            Expression::of(&snapshot(0, 100, 100, Mood::Sad), 100),
            Expression::Sad
        );
    }

    #[test]
    fn care_actions_map_to_their_reactions() {
        assert_eq!(Reaction::of_care(CareAction::Feed), Reaction::Eat);
        assert_eq!(Reaction::of_care(CareAction::Play), Reaction::Play);
        assert_eq!(Reaction::of_care(CareAction::Rest), Reaction::Rest);
    }

    #[test]
    fn arcs_bulge_in_the_requested_direction() {
        let smile = arc(Pos2::ZERO, 10.0, 4.0, Stroke::NONE);
        let Shape::Path(path) = smile else {
            panic!("an arc is a path")
        };
        let middle = path.points[path.points.len() / 2];
        assert!(
            middle.y > path.points[0].y,
            "a positive bulge dips in the middle"
        );
    }
}
