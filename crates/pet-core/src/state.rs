//! The persistent pet state.

use crate::rules::Rules;

/// Needs are stored scaled by this factor (milliseconds per hour): one need
/// unit equals `NEED_SCALE` internal ticks, and decaying `r` units per hour
/// for `t` milliseconds removes exactly `r * t` ticks. No rounding, so time
/// can be split arbitrarily without drift.
pub const NEED_SCALE: u64 = 3_600_000;

/// One of the pet's needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Hunger,
    Happiness,
    Energy,
}

/// The pet's visible mood.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mood {
    Content,
    /// At least one need has dropped to zero. The pet does not die and keeps
    /// earning points.
    Sad,
}

/// Level, and progress towards the next one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelProgress {
    pub level: u32,
    pub xp_into_level: u64,
    pub xp_for_next_level: u64,
}

/// Everything the game remembers. Plain data, so the host can persist it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PetState {
    /// Needs in `NEED_SCALE` ticks (`need_max * NEED_SCALE` is full).
    pub hunger: u64,
    pub happiness: u64,
    pub energy: u64,
    /// Spendable point balance.
    pub points: u64,
    /// Total XP (points ever spent).
    pub xp: u64,
    /// Weighted-token fraction not yet worth a point, in
    /// `1 / token_weight_scale` token units.
    pub token_remainder: u64,
    /// Active milliseconds not yet worth a point.
    pub active_remainder_ms: u64,
}

impl PetState {
    /// A fresh pet: all needs full, no points, level 1.
    pub fn new(rules: &Rules) -> Self {
        let full = u64::from(rules.need_max) * NEED_SCALE;
        Self {
            hunger: full,
            happiness: full,
            energy: full,
            points: 0,
            xp: 0,
            token_remainder: 0,
            active_remainder_ms: 0,
        }
    }

    /// Raw scaled value of a need.
    pub fn need_ticks(&self, need: Need) -> u64 {
        match need {
            Need::Hunger => self.hunger,
            Need::Happiness => self.happiness,
            Need::Energy => self.energy,
        }
    }

    pub(crate) fn need_ticks_mut(&mut self, need: Need) -> &mut u64 {
        match need {
            Need::Hunger => &mut self.hunger,
            Need::Happiness => &mut self.happiness,
            Need::Energy => &mut self.energy,
        }
    }

    /// Need value in whole units, rounded up so it is `0` exactly when the
    /// need is empty.
    pub fn need(&self, need: Need) -> u32 {
        let units = self.need_ticks(need).div_ceil(NEED_SCALE);
        u32::try_from(units).unwrap_or(u32::MAX)
    }

    /// `Sad` while any need is empty.
    pub fn mood(&self) -> Mood {
        if self.hunger == 0 || self.happiness == 0 || self.energy == 0 {
            Mood::Sad
        } else {
            Mood::Content
        }
    }

    /// Current level (starts at 1).
    pub fn level(&self, rules: &Rules) -> u32 {
        self.level_progress(rules).level
    }

    /// Level plus progress. Leaving level `N` costs `level_xp_step * N` XP,
    /// so reaching level `L + 1` needs `step * L * (L + 1) / 2` XP in total.
    pub fn level_progress(&self, rules: &Rules) -> LevelProgress {
        let step = u128::from(rules.level_xp_step.max(1));
        let xp = u128::from(self.xp);
        // Largest L with L * (L + 1) / 2 <= xp / step.
        let k = xp / step;
        let completed = ((8 * k + 1).isqrt() - 1) / 2;
        let spent = step * completed * (completed + 1) / 2;
        LevelProgress {
            level: u32::try_from(completed + 1).unwrap_or(u32::MAX),
            xp_into_level: u64::try_from(xp - spent).unwrap_or(u64::MAX),
            xp_for_next_level: u64::try_from(step * (completed + 1)).unwrap_or(u64::MAX),
        }
    }
}
