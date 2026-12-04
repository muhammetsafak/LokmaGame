//! The pet, drawn as pixel art (no image files).
//!
//! The sprite itself lives in `sprite.rs`: a low-resolution grid that is scaled
//! up here by a whole number of device pixels, drawn as flat, sharp-edged
//! squares. Every movement is a whole number of sprite pixels.
//!
//! Everything here is a pure function of the snapshot, the clock and the
//! running reaction: the face follows the pet's needs, the body breathes, and a
//! care action plays a short reaction. Nothing is decided here that the game
//! rules own; the thresholds are about what the face looks like.

use std::f32::consts::{PI, TAU};

use eframe::egui::{Color32, FontId, Mesh, Painter, Pos2, Rect, Shape, Stroke, StrokeKind, Vec2};

use super::sprite::{self, Brows, Eyes, Face, Grid, Mouth, Pixel, Stamp};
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

/// Why the pet is trying to get the user's attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nudge {
    /// The activity streak is about to break: hops, and says so.
    Warn,
    /// The streak is gone and the user is away: sways slowly and asks where
    /// they are. Stays until they are back.
    Call,
}

impl Nudge {
    /// What the pet's speech bubble says.
    pub fn text(self) -> &'static str {
        match self {
            Self::Warn => "Seri bozulmak üzere!",
            Self::Call => "Neredesin?",
        }
    }

    fn colour(self) -> Color32 {
        match self {
            Self::Warn => theme::WARN,
            Self::Call => theme::TEXT,
        }
    }
}

/// What to draw this frame.
#[derive(Debug, Clone, Copy)]
pub struct Look {
    pub expression: Expression,
    /// A nudge to show, if the pet is calling for the user.
    pub nudge: Option<Nudge>,
    /// Whether a warning still hops. The hopping runs at the fast frame rate,
    /// so the caller ends it after a while; the bubble stays either way.
    pub nudge_lively: bool,
    /// The care reaction and how many seconds it has been playing.
    pub reaction: Option<(Reaction, f32)>,
    /// Seconds since the level-up started, while its sparkles play.
    pub sparkles: Option<f32>,
}

/// Size of one sprite pixel on screen, in points. It is rounded to the nearest
/// whole number of device pixels (3 points are 4 pixels at a display scale of
/// 1.25, for example, and never fewer than 1), so every sprite pixel is equally
/// big and nothing blurs or leaves a seam.
const CELL_POINTS: f32 = 3.0;
/// The ground line, from the top of the stage.
const GROUND: f32 = 160.0;
/// Highest hop of the play reaction, in sprite pixels.
const HOP_CELLS: f32 = 7.0;
/// Widest sideways shake of the refusal, in sprite pixels.
const SHAKE_CELLS: f32 = 2.0;

/// The warning hops come in bursts of two, one burst per period (seconds).
const WARN_PERIOD: f64 = 1.6;
/// How long a burst lasts, in seconds; the rest of the period is still.
const WARN_BURST: f64 = 0.8;
/// Height of the warning hops, in sprite pixels.
const WARN_HOP_CELLS: f32 = 2.0;
/// The calling pet takes one step of its sway this often (seconds): slow
/// enough for the calm frame rate to show every step.
const CALL_STEP_SECONDS: f64 = 1.5;
/// The sway, in sprite pixels from the resting place: right, back, left, back.
const CALL_SWAY: [i32; 4] = [0, 1, 0, -1];

/// Room between the speech bubble's tail tip and the top of the sprite grid,
/// and the tail's height, in points.
const BUBBLE_TIP_GAP: f32 = 2.0;
const BUBBLE_TAIL: f32 = 5.0;

/// Where the sprite grid sits on screen. Every coordinate is `origin + n * cell`
/// computed the same way for both neighbours of an edge, so adjacent squares
/// share bit-identical edges.
struct Raster {
    left: f32,
    top: f32,
    cell: f32,
}

impl Raster {
    fn x(&self, column: i32) -> f32 {
        self.left + column as f32 * self.cell
    }

    fn y(&self, row: i32) -> f32 {
        self.top + row as f32 * self.cell
    }

    /// Adds a `width` x 1 run of sprite pixels at `(column, row)`.
    fn run(&self, mesh: &mut Mesh, column: i32, row: i32, width: i32, colour: Color32) {
        let rect = Rect::from_min_max(
            Pos2::new(self.x(column), self.y(row)),
            Pos2::new(self.x(column + width), self.y(row + 1)),
        );
        mesh.add_colored_rect(rect, colour);
    }

    /// Draws a whole grid, merging horizontal runs of one colour.
    fn grid(&self, painter: &Painter, grid: &Grid, sad: bool) {
        let mut mesh = Mesh::default();
        for y in 0..grid.height() {
            let row = grid.row(y);
            let mut x = 0;
            while x < row.len() {
                let pixel = row[x];
                let mut end = x + 1;
                while end < row.len() && row[end] == pixel {
                    end += 1;
                }
                if pixel != Pixel::Clear {
                    self.run(
                        &mut mesh,
                        x as i32,
                        y as i32,
                        (end - x) as i32,
                        sprite::colour(pixel, sad),
                    );
                }
                x = end;
            }
        }
        painter.add(Shape::mesh(mesh));
    }

    /// Draws a stamp with its top-left pixel at `(column, row)` (either may be
    /// outside the grid), faded to `opacity`.
    fn stamp(&self, painter: &Painter, stamp: &Stamp, column: i32, row: i32, opacity: f32) {
        let mut mesh = Mesh::default();
        for (x, y, pixel) in stamp.cells(false) {
            let colour = sprite::colour(pixel, false).gamma_multiply(opacity);
            self.run(&mut mesh, column + x as i32, row + y as i32, 1, colour);
        }
        painter.add(Shape::mesh(mesh));
    }
}

/// Draws the pet into `stage` at time `time` (seconds).
pub fn paint(painter: &Painter, stage: Rect, time: f64, look: &Look) {
    let expression = look.expression;
    let reaction = look.reaction.map(|(reaction, _)| reaction);
    let progress = look.reaction.map_or(0.0, |(_, seconds)| {
        (seconds / REACTION_SECONDS).clamp(0.0, 1.0)
    });
    let seconds = look.reaction.map_or(0.0, |(_, seconds)| seconds);

    // Breathing: slower and shallower when the pet feels bad or rests. The
    // sprite breathes in by growing one pixel row taller at the top.
    let (period, breathes_in_from) = match (expression, reaction) {
        (_, Some(Reaction::Rest)) | (Expression::Sleepy, _) => (6.0, 0.4),
        (Expression::Sad, _) => (5.0, 0.85),
        _ => (4.0, 0.5),
    };
    let breath = ((time as f32 * TAU / period).sin() * 0.5 + 0.5).clamp(0.0, 1.0);
    let mut lift = u32::from(breath >= breathes_in_from);

    // Per-reaction body motion, in whole sprite pixels.
    let mut hop = 0;
    let mut shake = 0;
    match reaction {
        Some(Reaction::Play) => {
            hop = ((progress * PI * 3.0).sin().abs() * HOP_CELLS * (1.0 - progress * 0.3)).round()
                as i32
        }
        Some(Reaction::Refuse) => {
            shake = ((progress * PI * 6.0).sin() * SHAKE_CELLS * (1.0 - progress)).round() as i32
        }
        Some(Reaction::Eat) => lift = u32::from((seconds * TAU * 2.5).sin() > 0.0),
        _ => {}
    }
    // A care reaction has the body's attention; the nudge moves it otherwise.
    if reaction.is_none() {
        match look.nudge {
            Some(Nudge::Warn) if look.nudge_lively => hop = warn_hop(time),
            Some(Nudge::Call) => shake = call_sway(time),
            Some(Nudge::Warn) | None => {}
        }
    }

    // Place the grid on whole device pixels.
    let ppp = painter.pixels_per_point();
    let snap = |value: f32| (value * ppp).round() / ppp;
    let cell = (CELL_POINTS * ppp).round().max(1.0) / ppp;
    let width = sprite::CHARACTER_WIDTH as i32;
    let height = sprite::CHARACTER_HEIGHT as i32;
    let ground = snap(stage.top() + GROUND);
    let left = snap(stage.center().x - (width / 2) as f32 * cell);
    let raster = Raster {
        left,
        top: ground - height as f32 * cell,
        cell,
    };
    let body = Raster {
        left: raster.left + shake as f32 * cell,
        top: raster.top - hop as f32 * cell,
        cell,
    };

    let floor = Raster {
        top: raster.top,
        ..body
    };
    paint_shadow(painter, &floor, hop);

    let sad = expression == Expression::Sad;
    let blinking = (time % 4.6) < 0.5;
    let face = face_of(expression, look.reaction, blinking, time);
    body.grid(painter, &sprite::character(lift, &face), sad);

    // Effects hang on the same pixel grid as the body they belong to.
    if let Some(seconds) = look.sparkles {
        paint_sparkles(painter, &body, seconds);
    }
    if reaction == Some(Reaction::Rest) || (expression == Expression::Sleepy && reaction.is_none())
    {
        paint_zzz(painter, &body, time);
    }
    if let Some(nudge) = look.nudge {
        paint_bubble(painter, stage, raster.top, nudge);
    }
}

/// Height of the warning hop at `time`, in whole sprite pixels: two arcs, then
/// still until the next burst.
fn warn_hop(time: f64) -> i32 {
    let phase = time.rem_euclid(WARN_PERIOD);
    if phase >= WARN_BURST {
        return 0;
    }
    let arcs = (phase / WARN_BURST) as f32 * TAU;
    (arcs.sin().abs() * WARN_HOP_CELLS).round() as i32
}

/// Sideways offset of the calling pet at `time`, in whole sprite pixels.
fn call_sway(time: f64) -> i32 {
    let step = (time.max(0.0) / CALL_STEP_SECONDS) as usize;
    CALL_SWAY[step % CALL_SWAY.len()]
}

/// The speech bubble above the pet's head, with a tail pointing down at it.
/// `head_top` is the top of the sprite grid at rest; the bubble does not hop
/// with the body, so the text holds still. It sits below the toast.
fn paint_bubble(painter: &Painter, stage: Rect, head_top: f32, nudge: Nudge) {
    let ppp = painter.pixels_per_point();
    let snap = |value: f32| (value * ppp).round() / ppp;
    let colour = nudge.colour();
    let galley = painter.layout(
        nudge.text().to_owned(),
        FontId::proportional(13.0),
        colour,
        stage.width() - 24.0,
    );
    let size = galley.size() + Vec2::new(20.0, 10.0);
    let bottom = snap(head_top - BUBBLE_TIP_GAP - BUBBLE_TAIL);
    let centre = snap(stage.center().x);
    let rect = Rect::from_min_max(
        Pos2::new(snap(centre - size.x / 2.0), snap(bottom - size.y)),
        Pos2::new(snap(centre + size.x / 2.0), bottom),
    );
    let edge = Stroke::new(1.0, theme::CARD_EDGE);
    painter.rect_filled(rect, 10.0, theme::CARD);
    painter.rect_stroke(rect, 10.0, edge, StrokeKind::Inside);

    // The tail covers the bubble's edge where it joins, then gets its own.
    let tip = Pos2::new(centre, bottom + BUBBLE_TAIL);
    let left = Pos2::new(centre - 4.0, bottom - 0.5);
    let right = Pos2::new(centre + 4.0, bottom - 0.5);
    painter.add(Shape::convex_polygon(
        vec![left, right, tip],
        theme::CARD,
        Stroke::NONE,
    ));
    painter.line_segment([left, tip], edge);
    painter.line_segment([right, tip], edge);
    painter.galley(rect.min + Vec2::new(10.0, 5.0), galley, colour);
}

/// A flat oval on the ground under the feet, three rows tall (the grid's last
/// row and the two below it): smaller and lighter while the pet is in the air.
/// `ground` is the grid as it stands on the floor, not hopping.
fn paint_shadow(painter: &Painter, ground: &Raster, hop: i32) {
    let (half, opacity) = match hop {
        0 => (14, 1.0),
        1..=3 => (12, 0.7),
        _ => (10, 0.5),
    };
    let middle = (sprite::CHARACTER_WIDTH / 2) as i32;
    let colour = theme::SHADOW.gamma_multiply(opacity);
    let mut mesh = Mesh::default();
    let last = sprite::CHARACTER_HEIGHT as i32 - 1;
    for (row, half) in [(last, half - 3), (last + 1, half), (last + 2, half - 3)] {
        ground.run(&mut mesh, middle - half, row, half * 2, colour);
    }
    painter.add(Shape::mesh(mesh));
}

/// What the face shows, from the pet's expression, the running reaction (and
/// how long it has played) and whether it is blinking.
fn face_of(
    expression: Expression,
    reaction: Option<(Reaction, f32)>,
    blinking: bool,
    time: f64,
) -> Face {
    let (kind, seconds) = match reaction {
        Some((kind, seconds)) => (Some(kind), seconds),
        None => (None, 0.0),
    };
    let eyes = match (kind, expression) {
        (Some(Reaction::Rest), _) => Eyes::Closed,
        (Some(Reaction::Play | Reaction::Eat), _) => Eyes::Cheerful,
        (_, Expression::Sleepy) => Eyes::Slits,
        (_, Expression::Happy) if !blinking => Eyes::Cheerful,
        _ if blinking => Eyes::Closed,
        _ => Eyes::Open,
    };
    // Brows: raised inner ends read as worry or sorrow.
    let brows = match expression {
        Expression::Worried if eyes != Eyes::Closed => Brows::Worried,
        Expression::Sad if eyes != Eyes::Closed => Brows::Sad,
        _ => Brows::None,
    };
    let mouth = match (kind, expression) {
        (Some(Reaction::Eat), _) => {
            let open = (seconds * TAU * 2.5).sin().abs();
            Mouth::Chew(if open < 0.34 {
                0
            } else if open < 0.67 {
                1
            } else {
                2
            })
        }
        (Some(Reaction::Refuse), _) => Mouth::Pout,
        (Some(Reaction::Play), _) | (_, Expression::Happy) => Mouth::Smile,
        (Some(Reaction::Rest), _) => Mouth::Ring,
        (_, Expression::Calm) => Mouth::Calm,
        (_, Expression::Worried) => Mouth::Wobble,
        (_, Expression::Sleepy) => Mouth::Ring,
        (_, Expression::Sad) => Mouth::Frown,
    };
    Face {
        eyes,
        brows,
        mouth,
        cheeks: expression != Expression::Sad,
        // A sad pet cries: the tear drips down in four steps, once a second.
        tear: (expression == Expression::Sad)
            .then(|| (((time as f32 * 0.8) % 1.0) * 4.0).min(3.0) as u8),
    }
}

/// The face of a pet at rest (no reaction, eyes open unless the expression
/// closes them), for the tray icon.
pub(super) fn resting_face(expression: Expression) -> Face {
    face_of(expression, None, false, 0.0)
}

fn paint_sparkles(painter: &Painter, body: &Raster, seconds: f32) {
    // Sparkles blink out in four steps rather than fading smoothly.
    let fade = (1.0 - seconds / (REACTION_SECONDS * 1.6)).clamp(0.0, 1.0);
    if fade <= 0.0 {
        return;
    }
    let opacity = (fade * 4.0).ceil() / 4.0;
    let spots = [
        (-1.0_f32, -0.9_f32, 0.0_f32),
        (1.1, -0.7, 0.3),
        (-0.8, 0.2, 0.6),
        (0.9, 0.5, 0.15),
    ];
    // Around the body, a little outside its oval.
    let reach = sprite::BODY_RX + 5.1;
    for (dx, dy, phase) in spots {
        let rise = seconds * 2.3;
        let large = (seconds * 5.0 + phase * TAU).sin() > 0.0;
        let stamp = if large {
            &sprite::SPARKLE_LARGE
        } else {
            &sprite::SPARKLE_SMALL
        };
        let x = sprite::BODY_CENTRE_X + dx * reach - stamp.width() as f32 / 2.0;
        let y = sprite::BODY_CENTRE_Y + dy * sprite::BODY_RY - rise - stamp.height() as f32 / 2.0;
        body.stamp(painter, stamp, x.round() as i32, y.round() as i32, opacity);
    }
}

fn paint_zzz(painter: &Painter, body: &Raster, time: f64) {
    for index in 0..3 {
        let phase = ((time as f32 * 0.35) + index as f32 / 3.0) % 1.0;
        // Small, then bigger as it floats up and away.
        let stamp = &sprite::ZZZ[((phase * 3.0) as usize).min(2)];
        // Starts at the right edge of the sprite, level with the top of the ears.
        let x = sprite::CHARACTER_WIDTH as f32 - 1.0 + phase * 5.0 - stamp.width() as f32 / 2.0;
        let y = (sprite::EAR_Y - sprite::EAR_R).round() - phase * 8.7 - stamp.height() as f32 / 2.0;
        let opacity = ((1.0 - phase) * 4.0).ceil() / 4.0;
        body.stamp(painter, stamp, x.round() as i32, y.round() as i32, opacity);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{ProviderState, StorageStatus};
    use crate::store::LoadSource;
    use eframe::egui::Vec2;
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
            streak: pet_core::StreakStatus {
                streak_ms: 0,
                bonus_percent: 0,
                next_tier_ms: None,
                phase: pet_core::StreakPhase::Steady,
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

    const EXPRESSIONS: [Expression; 5] = [
        Expression::Happy,
        Expression::Calm,
        Expression::Worried,
        Expression::Sleepy,
        Expression::Sad,
    ];

    #[test]
    fn every_expression_has_its_own_resting_face() {
        let faces: Vec<_> = EXPRESSIONS.map(resting_face).to_vec();
        for (index, face) in faces.iter().enumerate() {
            assert!(
                !faces[..index].contains(face),
                "{:?} looks like an earlier expression",
                EXPRESSIONS[index]
            );
        }
        // Sorrow is told by a tear, a frown and sad brows; a cheerful pet has none.
        let sad = resting_face(Expression::Sad);
        assert_eq!(sad.mouth, Mouth::Frown);
        assert_eq!(sad.brows, Brows::Sad);
        assert!(sad.tear.is_some() && !sad.cheeks);
        let happy = resting_face(Expression::Happy);
        assert!(happy.tear.is_none() && happy.cheeks && happy.brows == Brows::None);
    }

    #[test]
    fn a_blink_closes_the_eyes_and_takes_the_brows_down() {
        let open = face_of(Expression::Worried, None, false, 0.0);
        assert_eq!((open.eyes, open.brows), (Eyes::Open, Brows::Worried));
        let blink = face_of(Expression::Worried, None, true, 0.0);
        assert_eq!((blink.eyes, blink.brows), (Eyes::Closed, Brows::None));
    }

    #[test]
    fn reactions_override_the_expression() {
        let eat = face_of(Expression::Sad, Some((Reaction::Eat, 0.1)), false, 0.0);
        assert!(matches!(eat.mouth, Mouth::Chew(_)));
        assert_eq!(eat.eyes, Eyes::Cheerful);
        let rest = face_of(Expression::Calm, Some((Reaction::Rest, 0.5)), false, 0.0);
        assert_eq!((rest.eyes, rest.mouth), (Eyes::Closed, Mouth::Ring));
        let refuse = face_of(Expression::Happy, Some((Reaction::Refuse, 0.5)), false, 0.0);
        assert_eq!(refuse.mouth, Mouth::Pout);
    }

    #[test]
    fn the_tear_drips_down_in_whole_rows_and_starts_over() {
        // One drip cycle is 1.25 s; sample it in 100 steps.
        let rows: Vec<u8> = (0..100)
            .map(|step| {
                face_of(Expression::Sad, None, false, f64::from(step) * 0.0125)
                    .tear
                    .expect("a sad pet cries")
            })
            .collect();
        assert_eq!(rows[0], 0, "a drip starts at the eye");
        assert_eq!(rows[99], 3, "and ends three rows down");
        assert!(
            rows.windows(2).all(|pair| pair[0] <= pair[1]),
            "it only falls"
        );
        for row in 0..=3 {
            assert!(rows.contains(&row), "row {row} is shown");
        }
        // The next cycle starts again from the eye.
        let next = face_of(Expression::Sad, None, false, 1.25).tear;
        assert_eq!(next, Some(0));
    }

    /// Paints into an off-screen context and returns the sprite-pixel squares
    /// it drew, as `(min_x, min_y, max_x, max_y)` in points.
    fn painted_squares(look: &Look, time: f64, ppp: f32) -> Vec<[f32; 4]> {
        use eframe::egui::{self, Context, RawInput};
        let ctx = Context::default();
        let mut input = RawInput::default();
        input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(ppp);
        let stage = Rect::from_min_size(Pos2::ZERO, Vec2::new(236.0, 176.0));
        let mut output = ctx.run_pass(input, |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            paint(&painter, stage, time, look);
        });
        output.textures_delta.clear();
        let mut squares = Vec::new();
        for clipped in &output.shapes {
            if let Shape::Mesh(mesh) = &clipped.shape {
                for triangle in mesh.indices.chunks(6) {
                    let points: Vec<Pos2> = triangle
                        .iter()
                        .map(|&index| mesh.vertices[index as usize].pos)
                        .collect();
                    let min_x = points.iter().map(|p| p.x).fold(f32::MAX, f32::min);
                    let max_x = points.iter().map(|p| p.x).fold(f32::MIN, f32::max);
                    let min_y = points.iter().map(|p| p.y).fold(f32::MAX, f32::min);
                    let max_y = points.iter().map(|p| p.y).fold(f32::MIN, f32::max);
                    squares.push([min_x, min_y, max_x, max_y]);
                }
            }
        }
        squares
    }

    #[test]
    fn every_edge_lies_on_a_device_pixel_at_any_display_scale() {
        let looks = [
            Look {
                expression: Expression::Happy,
                nudge: None,
                nudge_lively: true,
                reaction: Some((Reaction::Play, 0.4)),
                sparkles: Some(0.3),
            },
            // A warning hop in mid-air, and a sway step to the side.
            Look {
                expression: Expression::Calm,
                nudge: Some(Nudge::Warn),
                nudge_lively: true,
                reaction: None,
                sparkles: None,
            },
            Look {
                expression: Expression::Calm,
                nudge: Some(Nudge::Call),
                nudge_lively: true,
                reaction: None,
                sparkles: None,
            },
        ];
        for look in looks {
            // 0.2 s into a warning burst is the top of its first arc; 1.6 s
            // into the sway is its first step.
            for time in [0.2, 1.7] {
                for ppp in [1.0, 1.25, 1.5, 2.0] {
                    let squares = painted_squares(&look, time, ppp);
                    assert!(squares.len() > 50, "the pet is drawn");
                    for [min_x, min_y, max_x, max_y] in squares {
                        for edge in [min_x, min_y, max_x, max_y] {
                            let device = edge * ppp;
                            assert!(
                                (device - device.round()).abs() < 0.01,
                                "edge {edge} is not on a device pixel at {ppp}x"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Every piece of text a look paints.
    fn painted_texts(look: &Look, time: f64) -> Vec<String> {
        use eframe::egui::{self, Context, RawInput};
        let ctx = Context::default();
        let stage = Rect::from_min_size(Pos2::ZERO, Vec2::new(236.0, 176.0));
        let mut output = ctx.run_pass(RawInput::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            paint(&painter, stage, time, look);
        });
        output.textures_delta.clear();
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    fn look(nudge: Option<Nudge>) -> Look {
        Look {
            expression: Expression::Calm,
            nudge,
            nudge_lively: true,
            reaction: None,
            sparkles: None,
        }
    }

    #[test]
    fn a_nudge_is_said_in_a_bubble_and_no_nudge_says_nothing() {
        assert_eq!(
            painted_texts(&look(Some(Nudge::Warn)), 0.0),
            ["Seri bozulmak üzere!"]
        );
        assert_eq!(painted_texts(&look(Some(Nudge::Call)), 0.0), ["Neredesin?"]);
        assert!(painted_texts(&look(None), 0.0).is_empty());
    }

    #[test]
    fn the_warning_hops_twice_per_burst_then_keeps_still() {
        // Whole sprite pixels, never more than the declared height.
        let heights: Vec<i32> = (0..160)
            .map(|step| warn_hop(f64::from(step) * 0.01))
            .collect();
        assert!(heights.iter().all(|&h| (0..=2).contains(&h)));
        assert_eq!(heights[0], 0, "a burst starts on the ground");
        assert_eq!(heights[20], 2, "first arc peaks");
        assert_eq!(heights[40], 0, "and lands");
        assert_eq!(heights[60], 2, "second arc peaks");
        assert!(heights[80..].iter().all(|&h| h == 0), "then rest");
        // The next period starts the same way.
        assert_eq!(warn_hop(WARN_PERIOD + 0.25 * WARN_BURST), 2);
    }

    #[test]
    fn the_calling_pet_sways_one_sprite_pixel_at_a_time_and_comes_back() {
        let steps: Vec<i32> = (0..8)
            .map(|step| call_sway(f64::from(step) * CALL_STEP_SECONDS + 0.1))
            .collect();
        assert_eq!(steps, [0, 1, 0, -1, 0, 1, 0, -1]);
    }

    #[test]
    fn the_nudge_lifts_the_body_but_a_care_reaction_wins() {
        // Top of the first warning arc: the body is two sprite pixels up, so
        // some square lies higher than any does for the same look at rest.
        let highest = |look: &Look, time: f64| {
            painted_squares(look, time, 1.0)
                .iter()
                .map(|square| square[1])
                .fold(f32::MAX, f32::min)
        };
        let rest = highest(&look(None), 0.2);
        let hopping = highest(&look(Some(Nudge::Warn)), 0.2);
        assert!(hopping < rest, "{hopping} should be above {rest}");
        // A warning that is no longer lively keeps its bubble but stays down.
        let settled = Look {
            nudge_lively: false,
            ..look(Some(Nudge::Warn))
        };
        assert_eq!(highest(&settled, 0.2), rest);
        assert_eq!(painted_texts(&settled, 0.2), ["Seri bozulmak üzere!"]);
        // A refusal in the same moment owns the body: the nudge adds no hop.
        let refusing = |nudge| Look {
            reaction: Some((Reaction::Refuse, 0.0)),
            ..look(nudge)
        };
        assert_eq!(
            highest(&refusing(Some(Nudge::Warn)), 0.2),
            highest(&refusing(None), 0.2)
        );
    }

    #[test]
    fn every_look_paints_without_panicking() {
        for expression in EXPRESSIONS {
            let reactions = [
                None,
                Some((Reaction::Eat, 0.3)),
                Some((Reaction::Play, 0.7)),
                Some((Reaction::Rest, 1.0)),
                Some((Reaction::Refuse, 0.2)),
            ];
            for reaction in reactions {
                for nudge in [None, Some(Nudge::Warn), Some(Nudge::Call)] {
                    let look = Look {
                        expression,
                        nudge,
                        nudge_lively: true,
                        reaction,
                        sparkles: reaction.map(|(_, seconds)| seconds),
                    };
                    assert!(!painted_squares(&look, 3.3, 1.0).is_empty());
                }
            }
        }
    }
}
