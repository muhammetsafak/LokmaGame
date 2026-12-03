//! Pixel-art data of the pet, shared by the character and the tray icon.
//!
//! Everything is code: a palette of named pixels ([`Pixel`]), small hand-drawn
//! stamps (eyes, mouths, brows, sparkles, ...) and a body that is generated
//! from a few ovals on a low-resolution grid. The character is that grid scaled
//! up by a whole number; the tray icon is the head part of the same body with
//! the same stamps, read out one grid pixel per icon pixel. Because both are
//! built here from the same palette and the same face description, they cannot
//! drift apart.

use std::sync::OnceLock;

use eframe::egui::Color32;

use super::theme;

/// What a grid cell shows. One byte of palette index, resolved to a colour by
/// [`colour`] (the sad pet swaps the body colours).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pixel {
    Clear,
    Outline,
    Body,
    Light,
    Shade,
    Belly,
    InnerEar,
    Cheek,
    Dark,
    Shine,
    Tear,
    Sparkle,
    Zzz,
}

impl Pixel {
    /// The letter a stamp uses for this pixel.
    fn from_char(letter: char) -> Option<Self> {
        Some(match letter {
            '.' => Self::Clear,
            'O' => Self::Outline,
            'B' => Self::Body,
            'L' => Self::Light,
            'S' => Self::Shade,
            'b' => Self::Belly,
            'E' => Self::InnerEar,
            'C' => Self::Cheek,
            'I' => Self::Dark,
            'W' => Self::Shine,
            'T' => Self::Tear,
            '*' => Self::Sparkle,
            'z' => Self::Zzz,
            _ => return None,
        })
    }
}

/// The colour of a pixel. `sad` is the pale blue-grey body.
pub fn colour(pixel: Pixel, sad: bool) -> Color32 {
    match (pixel, sad) {
        (Pixel::Clear, _) => Color32::TRANSPARENT,
        (Pixel::Outline, false) => theme::OUTLINE,
        (Pixel::Outline, true) => theme::OUTLINE_SAD,
        (Pixel::Body, false) => theme::BODY,
        (Pixel::Body, true) => theme::BODY_SAD,
        (Pixel::Light, false) => theme::BODY_LIGHT,
        (Pixel::Light, true) => theme::BODY_SAD_LIGHT,
        (Pixel::Shade, false) => theme::BODY_SHADE,
        (Pixel::Shade, true) => theme::BODY_SAD_SHADE,
        (Pixel::Belly, _) => theme::BELLY,
        (Pixel::InnerEar, _) => theme::INNER_EAR,
        (Pixel::Cheek, _) => theme::CHEEK,
        (Pixel::Dark, _) => theme::INK,
        (Pixel::Shine, _) => theme::SHINE,
        (Pixel::Tear, _) => theme::TEAR,
        (Pixel::Sparkle, _) => theme::SPARKLE,
        (Pixel::Zzz, _) => theme::ZZZ,
    }
}

// ---------------------------------------------------------------------------
// Stamps
// ---------------------------------------------------------------------------

/// A small hand-drawn picture, one letter per pixel (see [`Pixel::from_char`]);
/// every row has the same length.
#[derive(Debug, Clone, Copy)]
pub struct Stamp {
    rows: &'static [&'static str],
}

impl Stamp {
    const fn new(rows: &'static [&'static str]) -> Self {
        Self { rows }
    }

    pub fn width(&self) -> usize {
        self.rows[0].len()
    }

    pub fn height(&self) -> usize {
        self.rows.len()
    }

    /// The pixels that are not clear, as `(x, y, pixel)`; mirrored left to
    /// right when `flip` is set.
    pub fn cells(&self, flip: bool) -> impl Iterator<Item = (usize, usize, Pixel)> + '_ {
        let width = self.width();
        self.rows.iter().enumerate().flat_map(move |(y, row)| {
            row.chars().enumerate().filter_map(move |(x, letter)| {
                let pixel = Pixel::from_char(letter).expect("stamps use known letters");
                let x = if flip { width - 1 - x } else { x };
                (pixel != Pixel::Clear).then_some((x, y, pixel))
            })
        })
    }
}

pub const EYE_OPEN: Stamp = Stamp::new(&[".II.", "IWII", "IIII", "IIII", ".II."]);
pub const EYE_CLOSED: Stamp = Stamp::new(&["I..I", ".II."]);
pub const EYE_CHEERFUL: Stamp = Stamp::new(&[".II.", "I..I"]);
pub const EYE_SLITS: Stamp = Stamp::new(&["IIII", ".II."]);

/// Brows are drawn for the left eye and mirrored for the right one: the inner
/// end (towards the face's middle) is the high one.
pub const BROW_WORRIED: Stamp = Stamp::new(&["..II", "II.."]);
pub const BROW_SAD: Stamp = Stamp::new(&["..II", ".II.", "II.."]);

pub const MOUTH_SMILE: Stamp = Stamp::new(&["I......I", ".I....I.", "..IIII.."]);
pub const MOUTH_CALM: Stamp = Stamp::new(&["I....I", ".IIII."]);
pub const MOUTH_WOBBLE: Stamp = Stamp::new(&["I.II.I", ".I..I."]);
pub const MOUTH_FROWN: Stamp = Stamp::new(&["..IIII..", ".I....I.", "I......I"]);
pub const MOUTH_POUT: Stamp = Stamp::new(&[".IIII.", "I....I"]);
pub const MOUTH_RING: Stamp = Stamp::new(&[".II.", "I..I", ".II."]);
/// Chewing: the mouth opens in three steps.
pub const MOUTH_CHEW: [Stamp; 3] = [
    Stamp::new(&["IIII"]),
    Stamp::new(&["IIII", ".II."]),
    Stamp::new(&[".II.", "IIII", ".II."]),
];

pub const CHEEK: Stamp = Stamp::new(&["CCC", "CCC"]);
pub const TEAR: Stamp = Stamp::new(&[".T", "TT", "TT"]);

pub const SPARKLE_SMALL: Stamp = Stamp::new(&[".*.", "***", ".*."]);
pub const SPARKLE_LARGE: Stamp = Stamp::new(&["..*..", "..*..", "*****", "..*..", "..*.."]);

/// The sleeping "z", in three sizes.
pub const ZZZ: [Stamp; 3] = [
    Stamp::new(&["zzzz", "..z.", ".z..", "zzzz"]),
    Stamp::new(&["zzzzz", "...z.", "..z..", ".z...", "zzzzz"]),
    Stamp::new(&["zzzzzz", "....z.", "...z..", "..z...", ".z....", "zzzzzz"]),
];

// ---------------------------------------------------------------------------
// Grid
// ---------------------------------------------------------------------------

/// A rectangle of pixels, row by row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grid {
    width: usize,
    height: usize,
    cells: Vec<Pixel>,
}

impl Grid {
    fn empty(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            cells: vec![Pixel::Clear; width * height],
        }
    }

    #[cfg(test)]
    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    #[cfg(test)]
    pub fn get(&self, x: usize, y: usize) -> Pixel {
        self.cells[y * self.width + x]
    }

    /// Row `y` as a slice.
    pub fn row(&self, y: usize) -> &[Pixel] {
        &self.cells[y * self.width..(y + 1) * self.width]
    }

    /// Draws a stamp with its top-left corner at `(x, y)`; whatever falls
    /// outside the grid is dropped.
    fn stamp(&mut self, stamp: &Stamp, x: i32, y: i32, flip: bool) {
        for (dx, dy, pixel) in stamp.cells(flip) {
            let (gx, gy) = (x + dx as i32, y + dy as i32);
            if (0..self.width as i32).contains(&gx) && (0..self.height as i32).contains(&gy) {
                self.cells[gy as usize * self.width + gx as usize] = pixel;
            }
        }
    }

    /// The grid as 8-bit RGBA, row by row (clear pixels are transparent).
    pub fn to_rgba(&self, sad: bool) -> Vec<u8> {
        self.cells
            .iter()
            .flat_map(|&pixel| colour(pixel, sad).to_array())
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Face
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eyes {
    Open,
    Closed,
    Cheerful,
    Slits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Brows {
    None,
    Worried,
    Sad,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mouth {
    Smile,
    Calm,
    Wobble,
    Frown,
    Pout,
    Ring,
    /// Chewing, with the mouth open 0, 1 or 2 steps beyond a slit.
    Chew(u8),
}

/// What the face shows; the character and the tray icon both draw this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Face {
    pub eyes: Eyes,
    pub brows: Brows,
    pub mouth: Mouth,
    pub cheeks: bool,
    /// A tear, and how far down its drip has got (0..=3 rows).
    pub tear: Option<u8>,
}

/// Left column of the left eye and of the left cheek; the right ones are the
/// mirror images.
const EYE_X: i32 = 8;
const CHEEK_X: i32 = 6;

impl Face {
    fn draw(&self, grid: &mut Grid, anatomy: &Anatomy) {
        let width = grid.width as i32;
        let (eye, eye_dy) = match self.eyes {
            Eyes::Open => (&EYE_OPEN, 0),
            Eyes::Closed => (&EYE_CLOSED, 2),
            Eyes::Cheerful => (&EYE_CHEERFUL, 1),
            Eyes::Slits => (&EYE_SLITS, 2),
        };
        let eye_y = anatomy.eye_top + eye_dy;
        let eye_width = eye.width() as i32;
        grid.stamp(eye, EYE_X, eye_y, false);
        grid.stamp(eye, width - EYE_X - eye_width, eye_y, false);

        let brow = match self.brows {
            Brows::None => None,
            Brows::Worried => Some(&BROW_WORRIED),
            Brows::Sad => Some(&BROW_SAD),
        };
        if let Some(brow) = brow {
            let y = anatomy.brow_bottom + 1 - brow.height() as i32;
            grid.stamp(brow, EYE_X, y, false);
            grid.stamp(brow, width - EYE_X - brow.width() as i32, y, true);
        }

        let (mouth, mouth_dy) = match self.mouth {
            Mouth::Smile => (&MOUTH_SMILE, 0),
            Mouth::Calm => (&MOUTH_CALM, 0),
            Mouth::Wobble => (&MOUTH_WOBBLE, 0),
            Mouth::Frown => (&MOUTH_FROWN, 1),
            Mouth::Pout => (&MOUTH_POUT, 1),
            Mouth::Ring => (&MOUTH_RING, 0),
            Mouth::Chew(open) => (&MOUTH_CHEW[usize::from(open).min(2)], 0),
        };
        grid.stamp(
            mouth,
            (width - mouth.width() as i32) / 2,
            anatomy.mouth_top + mouth_dy,
            false,
        );

        if self.cheeks {
            let cheek_width = CHEEK.width() as i32;
            grid.stamp(&CHEEK, CHEEK_X, anatomy.cheek_top, false);
            grid.stamp(
                &CHEEK,
                width - CHEEK_X - cheek_width,
                anatomy.cheek_top,
                false,
            );
        }
        if let Some(drip) = self.tear {
            grid.stamp(
                &TEAR,
                EYE_X,
                anatomy.tear_top + i32::from(drip.min(3)),
                false,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Body
// ---------------------------------------------------------------------------

/// An oval in grid coordinates (a pixel `(x, y)` has its centre at
/// `(x + 0.5, y + 0.5)`).
#[derive(Debug, Clone, Copy)]
struct Oval {
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
}

impl Oval {
    const fn new(cx: f32, cy: f32, rx: f32, ry: f32) -> Self {
        Self { cx, cy, rx, ry }
    }

    fn contains(&self, x: usize, y: usize) -> bool {
        let dx = (x as f32 + 0.5 - self.cx) / self.rx;
        let dy = (y as f32 + 0.5 - self.cy) / self.ry;
        dx * dx + dy * dy <= 1.0
    }
}

/// How one body is laid out on its grid. All of it is mirrored about the
/// vertical middle line `width / 2`.
struct Anatomy {
    width: usize,
    height: usize,
    body: Oval,
    ear_y: f32,
    ear_dx: f32,
    ear_r: f32,
    inner_ear_r: f32,
    /// One foot (the other is mirrored): `dx` from the middle, and the oval.
    feet: Option<(f32, Oval)>,
    belly: Oval,
    highlight: Oval,
    /// First row of the open eyes, last row of the brows, first row of the
    /// mouth, of the cheeks and of the tear.
    eye_top: i32,
    brow_bottom: i32,
    mouth_top: i32,
    cheek_top: i32,
    tear_top: i32,
}

/// The whole pet, standing. The grid is as high as it gets while breathing in
/// (`lift` 1); breathing out leaves the top row empty.
const CHARACTER: Anatomy = Anatomy {
    width: CHARACTER_WIDTH,
    height: CHARACTER_HEIGHT,
    body: Oval::new(BODY_CENTRE_X, BODY_CENTRE_Y, BODY_RX, BODY_RY),
    ear_y: EAR_Y,
    ear_dx: 9.5,
    ear_r: EAR_R,
    inner_ear_r: 2.4,
    feet: Some((6.5, Oval::new(0.0, 27.0, 4.5, 2.4))),
    belly: Oval::new(16.0, 21.0, 8.2, 5.0),
    highlight: Oval::new(12.5, 7.6, 3.0, 1.2),
    eye_top: 12,
    brow_bottom: 10,
    mouth_top: 19,
    cheek_top: 17,
    tear_top: 17,
};

/// The head alone (ears, round face, no feet): the tray icon. It fills a
/// 32 x 32 icon exactly, one grid pixel per icon pixel.
const HEAD: Anatomy = Anatomy {
    width: HEAD_SIZE,
    height: HEAD_SIZE,
    body: Oval::new(16.0, 19.0, 14.9, 12.4),
    ear_y: 6.2,
    ear_dx: 9.5,
    ear_r: 5.2,
    inner_ear_r: 2.8,
    feet: None,
    belly: Oval::new(16.0, 26.0, 8.2, 4.6),
    highlight: Oval::new(13.0, 10.6, 3.0, 1.2),
    eye_top: 15,
    brow_bottom: 13,
    mouth_top: 23,
    cheek_top: 21,
    tear_top: 20,
};

/// Width and height of the character's grid, in pixels.
pub const CHARACTER_WIDTH: usize = 32;
pub const CHARACTER_HEIGHT: usize = 30;
/// The character's body oval (breathing out) and ear, in grid coordinates. The
/// effects around the pet (sparkles, "z") are placed from these.
pub const BODY_CENTRE_X: f32 = CHARACTER_WIDTH as f32 / 2.0;
pub const BODY_CENTRE_Y: f32 = 16.0;
pub const BODY_RX: f32 = 14.9;
pub const BODY_RY: f32 = 11.4;
pub const EAR_Y: f32 = 6.5;
pub const EAR_R: f32 = 4.6;
/// Side of the tray icon, in pixels.
pub const HEAD_SIZE: usize = 32;

impl Anatomy {
    /// The body without a face. `lift` (0 or 1) is how many rows taller the
    /// top half is: the pet breathing in. The feet stay where they are.
    fn build(&self, lift: u32) -> Grid {
        let lift = lift as f32;
        let (w, h) = (self.width, self.height);
        let middle = w as f32 / 2.0;
        let body = Oval {
            cy: self.body.cy - lift * 0.5,
            ry: self.body.ry + lift * 0.5,
            ..self.body
        };
        let ears = [-1.0_f32, 1.0].map(|side| {
            let ear = Oval::new(
                middle + side * self.ear_dx,
                self.ear_y - lift,
                self.ear_r,
                self.ear_r,
            );
            let inner = Oval::new(ear.cx, ear.cy + 1.0, self.inner_ear_r, self.inner_ear_r);
            (ear, inner)
        });
        let feet = self.feet.map(|(dx, oval)| {
            [-1.0_f32, 1.0].map(|side| Oval {
                cx: middle + side * dx,
                ..oval
            })
        });
        let lit = Oval {
            cy: self.highlight.cy - lift,
            ..self.highlight
        };
        let shifted = Oval {
            cx: body.cx - 1.3,
            cy: body.cy - 1.6,
            ..body
        };

        let mask = |inside: &dyn Fn(usize, usize) -> bool| -> Vec<bool> {
            (0..w * h).map(|i| inside(i % w, i / w)).collect()
        };
        let in_body = mask(&|x, y| body.contains(x, y));
        let in_ear = mask(&|x, y| ears.iter().any(|(ear, _)| ear.contains(x, y)));
        let in_inner_ear = mask(&|x, y| ears.iter().any(|(_, inner)| inner.contains(x, y)));
        let in_foot =
            mask(&|x, y| feet.is_some_and(|feet| feet.iter().any(|foot| foot.contains(x, y))));
        let solid: Vec<bool> = (0..w * h)
            .map(|i| in_body[i] || in_ear[i] || in_foot[i])
            .collect();

        // Whether a neighbour (left, right, above, below) of a cell passes
        // `test`; cells outside the grid never do.
        let next_to = |test: &[bool], x: usize, y: usize| -> bool {
            [(-1_i32, 0_i32), (1, 0), (0, -1), (0, 1)]
                .iter()
                .any(|&(dx, dy)| {
                    let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                    (0..w as i32).contains(&nx)
                        && (0..h as i32).contains(&ny)
                        && test[ny as usize * w + nx as usize]
                })
        };
        // Ear cells the body does not cover: the body's edge against them is
        // outlined, so the ears read as separate from the head.
        let bare_ear: Vec<bool> = (0..w * h).map(|i| in_ear[i] && !in_body[i]).collect();

        let mut grid = Grid::empty(w, h);
        for y in 0..h {
            for x in 0..w {
                let i = y * w + x;
                let pixel = if in_body[i] {
                    if self.belly.contains(x, y) {
                        Pixel::Belly
                    } else if next_to(&bare_ear, x, y) {
                        Pixel::Outline
                    } else if lit.contains(x, y) {
                        Pixel::Light
                    } else if !shifted.contains(x, y) {
                        Pixel::Shade
                    } else {
                        Pixel::Body
                    }
                } else if in_foot[i] {
                    Pixel::Shade
                } else if in_ear[i] {
                    if in_inner_ear[i] {
                        Pixel::InnerEar
                    } else {
                        Pixel::Body
                    }
                } else if next_to(&solid, x, y) {
                    Pixel::Outline
                } else {
                    Pixel::Clear
                };
                grid.cells[i] = pixel;
            }
        }
        grid
    }

    fn with_face(&self, base: &Grid, face: &Face) -> Grid {
        let mut grid = base.clone();
        face.draw(&mut grid, self);
        grid
    }
}

/// The pet with `face`, breathing in when `lift` is 1 (0 otherwise).
pub fn character(lift: u32, face: &Face) -> Grid {
    static BASES: OnceLock<[Grid; 2]> = OnceLock::new();
    let bases = BASES.get_or_init(|| [CHARACTER.build(0), CHARACTER.build(1)]);
    CHARACTER.with_face(&bases[lift.min(1) as usize], face)
}

/// The pet's head with `face`: the tray icon's pixels, 32 x 32.
pub fn head(face: &Face) -> Grid {
    static BASE: OnceLock<Grid> = OnceLock::new();
    HEAD.with_face(BASE.get_or_init(|| HEAD.build(0)), face)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_STAMPS: &[&Stamp] = &[
        &EYE_OPEN,
        &EYE_CLOSED,
        &EYE_CHEERFUL,
        &EYE_SLITS,
        &BROW_WORRIED,
        &BROW_SAD,
        &MOUTH_SMILE,
        &MOUTH_CALM,
        &MOUTH_WOBBLE,
        &MOUTH_FROWN,
        &MOUTH_POUT,
        &MOUTH_RING,
        &MOUTH_CHEW[0],
        &MOUTH_CHEW[1],
        &MOUTH_CHEW[2],
        &CHEEK,
        &TEAR,
        &SPARKLE_SMALL,
        &SPARKLE_LARGE,
        &ZZZ[0],
        &ZZZ[1],
        &ZZZ[2],
    ];

    #[test]
    fn stamp_rows_have_equal_widths_and_known_letters() {
        for stamp in ALL_STAMPS {
            assert!(!stamp.rows.is_empty());
            let width = stamp.width();
            assert!(width > 0);
            for row in stamp.rows {
                assert_eq!(row.chars().count(), width, "ragged stamp {:?}", stamp.rows);
                assert_eq!(row.len(), width, "non-ASCII letter in {:?}", stamp.rows);
                for letter in row.chars() {
                    assert!(
                        Pixel::from_char(letter).is_some(),
                        "unknown letter {letter:?} in {:?}",
                        stamp.rows
                    );
                }
            }
            // Every stamp draws something.
            assert!(stamp.cells(false).count() > 0);
        }
    }

    #[test]
    fn symmetric_stamps_are_symmetric_where_the_face_mirrors_them() {
        // Mouths and cheeks sit on the middle line: they must not lean.
        let centred = [
            &MOUTH_SMILE,
            &MOUTH_CALM,
            &MOUTH_WOBBLE,
            &MOUTH_FROWN,
            &MOUTH_POUT,
            &MOUTH_RING,
            &MOUTH_CHEW[0],
            &MOUTH_CHEW[1],
            &MOUTH_CHEW[2],
        ];
        for stamp in centred {
            assert_eq!(stamp.width() % 2, 0, "{:?} cannot centre", stamp.rows);
            let mut plain: Vec<_> = stamp.cells(false).collect();
            let mut mirrored: Vec<_> = stamp.cells(true).collect();
            plain.sort_by_key(|&(x, y, _)| (y, x));
            mirrored.sort_by_key(|&(x, y, _)| (y, x));
            assert_eq!(plain, mirrored, "{:?} leans", stamp.rows);
        }
    }

    fn bare_grids() -> Vec<Grid> {
        vec![CHARACTER.build(0), CHARACTER.build(1), HEAD.build(0)]
    }

    #[test]
    fn grids_have_their_declared_size() {
        assert_eq!(
            (CHARACTER.build(0).width(), CHARACTER.build(0).height()),
            (CHARACTER_WIDTH, CHARACTER_HEIGHT)
        );
        assert_eq!(
            (HEAD.build(0).width(), HEAD.build(0).height()),
            (HEAD_SIZE, HEAD_SIZE)
        );
    }

    #[test]
    fn bodies_are_mirror_symmetric() {
        // The shape is symmetric; the light comes from the upper left, so the
        // highlight and the shade are not and count as plain body here.
        let flat = |pixel: Pixel| match pixel {
            Pixel::Light | Pixel::Shade => Pixel::Body,
            other => other,
        };
        for grid in bare_grids() {
            for y in 0..grid.height() {
                let row: Vec<_> = grid.row(y).iter().copied().map(flat).collect();
                let mut reversed = row.clone();
                reversed.reverse();
                assert_eq!(row, reversed, "row {y} leans");
            }
        }
    }

    #[test]
    fn bodies_are_outlined_and_stay_inside_their_grid() {
        for grid in bare_grids() {
            let (w, h) = (grid.width(), grid.height());
            for x in 0..w {
                for y in [0, h - 1] {
                    assert!(
                        matches!(grid.get(x, y), Pixel::Clear | Pixel::Outline),
                        "({x}, {y}) is cut off"
                    );
                }
            }
            for y in 0..h {
                for x in [0, w - 1] {
                    assert!(
                        matches!(grid.get(x, y), Pixel::Clear | Pixel::Outline),
                        "({x}, {y}) is cut off"
                    );
                }
            }
            // No coloured pixel touches empty space: the outline is closed.
            for y in 0..h {
                for x in 0..w {
                    let pixel = grid.get(x, y);
                    if matches!(pixel, Pixel::Clear | Pixel::Outline) {
                        continue;
                    }
                    for (dx, dy) in [(-1_i32, 0_i32), (1, 0), (0, -1), (0, 1)] {
                        let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                        let inside = (0..w as i32).contains(&nx) && (0..h as i32).contains(&ny);
                        assert!(
                            inside && grid.get(nx as usize, ny as usize) != Pixel::Clear,
                            "{pixel:?} at ({x}, {y}) is not outlined"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_head_fills_the_icon_edge_to_edge() {
        let grid = HEAD.build(0);
        let touches = |row: Option<usize>, column: Option<usize>| {
            (0..HEAD_SIZE).any(|i| {
                let (x, y) = (column.unwrap_or(i), row.unwrap_or(i));
                grid.get(x, y) == Pixel::Outline
            })
        };
        assert!(touches(Some(0), None), "ears reach the top edge");
        assert!(
            touches(Some(HEAD_SIZE - 1), None),
            "the chin reaches the bottom"
        );
        assert!(touches(None, Some(0)), "the face reaches the left edge");
        assert!(touches(None, Some(HEAD_SIZE - 1)), "and the right edge");
    }

    #[test]
    fn breathing_in_grows_the_top_without_moving_the_feet() {
        let (low, high) = (CHARACTER.build(0), CHARACTER.build(1));
        let top = |grid: &Grid| {
            (0..grid.height()).find(|&y| grid.row(y).iter().any(|&p| p != Pixel::Clear))
        };
        assert!(top(&high) < top(&low));
        let bottom = CHARACTER_HEIGHT - 1;
        assert_eq!(low.row(bottom), high.row(bottom));
        assert_eq!(low.row(bottom - 2), high.row(bottom - 2));
    }

    #[test]
    fn sad_pets_swap_the_body_colours_only() {
        assert_ne!(colour(Pixel::Body, true), colour(Pixel::Body, false));
        assert_ne!(colour(Pixel::Outline, true), colour(Pixel::Outline, false));
        assert_eq!(colour(Pixel::Dark, true), colour(Pixel::Dark, false));
        assert_eq!(colour(Pixel::Clear, false), Color32::TRANSPARENT);
    }

    fn cheerful() -> Face {
        Face {
            eyes: Eyes::Cheerful,
            brows: Brows::None,
            mouth: Mouth::Smile,
            cheeks: true,
            tear: None,
        }
    }

    #[test]
    fn a_face_changes_the_pixels_it_is_drawn_on() {
        let bare = HEAD.build(0);
        let with_face = head(&cheerful());
        assert_ne!(bare, with_face);
        // The face never reaches the outline.
        for x in 0..HEAD_SIZE {
            assert_eq!(bare.get(x, 0), with_face.get(x, 0));
            assert_eq!(bare.get(x, HEAD_SIZE - 1), with_face.get(x, HEAD_SIZE - 1));
        }
    }

    #[test]
    fn every_face_part_fits_inside_both_bodies() {
        // Drawn on a grid it does not fit, a stamp would be silently clipped.
        let faces = [Eyes::Open, Eyes::Closed, Eyes::Cheerful, Eyes::Slits]
            .into_iter()
            .flat_map(|eyes| {
                [Brows::None, Brows::Worried, Brows::Sad]
                    .into_iter()
                    .flat_map(move |brows| {
                        [
                            Mouth::Smile,
                            Mouth::Calm,
                            Mouth::Wobble,
                            Mouth::Frown,
                            Mouth::Pout,
                            Mouth::Ring,
                            Mouth::Chew(0),
                            Mouth::Chew(2),
                        ]
                        .into_iter()
                        .map(move |mouth| Face {
                            eyes,
                            brows,
                            mouth,
                            cheeks: true,
                            tear: Some(3),
                        })
                    })
            });
        for face in faces {
            for anatomy in [&CHARACTER, &HEAD] {
                let base = anatomy.build(0);
                let drawn = anatomy.with_face(&base, &face);
                // Everything the face drew is on body pixels, never on the
                // empty space or the outer outline.
                for y in 0..anatomy.height {
                    for x in 0..anatomy.width {
                        if drawn.get(x, y) != base.get(x, y) {
                            assert!(
                                !matches!(base.get(x, y), Pixel::Clear | Pixel::Outline),
                                "{face:?} draws over the edge at ({x}, {y})"
                            );
                        }
                    }
                }
            }
        }
    }
}
