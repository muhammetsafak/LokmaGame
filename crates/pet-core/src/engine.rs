//! State transitions. Pure functions over [`PetState`] and [`Rules`].

use std::fmt;

use crate::events::{Event, TokenUsage};
use crate::rules::{ActionRule, Rules};
use crate::state::{NEED_SCALE, Need, PetState};

/// Lets `elapsed_ms` of wall time pass: needs decay.
///
/// A negative span (clock moved backwards) changes nothing; a span longer than
/// [`Rules::offline_cap_ms`] counts as exactly that cap. Splitting a span
/// below the cap into several calls yields the same state as one call.
pub fn advance(state: &mut PetState, rules: &Rules, elapsed_ms: i64) {
    let elapsed = u64::try_from(elapsed_ms)
        .unwrap_or(0)
        .min(rules.offline_cap_ms);
    if elapsed == 0 {
        return;
    }
    let decay = |per_hour: u32| u64::from(per_hour).saturating_mul(elapsed);
    state.hunger = state
        .hunger
        .saturating_sub(decay(rules.hunger_decay_per_hour));
    state.happiness = state
        .happiness
        .saturating_sub(decay(rules.happiness_decay_per_hour));
    state.energy = state
        .energy
        .saturating_sub(decay(rules.energy_decay_per_hour));
}

/// Converts an event into points, adds them to the balance and returns how
/// many whole points were earned (base points plus streak bonus). Fractions
/// carry over in the state.
///
/// Events also drive the activity streak: input-active samples grow it, a
/// token flow resets the away counter without growing it, and
/// [`Rules::streak_break_ms`] without either resets it. The bonus uses the
/// multiplier from *before* the event.
pub fn apply(state: &mut PetState, rules: &Rules, event: &Event) -> u64 {
    let bonus_percent = state.bonus_percent(rules);
    let base = match event {
        Event::TokenUsage(usage) => token_points(state, rules, usage),
        Event::ActivitySample {
            elapsed_ms,
            idle_ms,
        } => activity_points(state, rules, *elapsed_ms, *idle_ms),
    };
    let earned = base.saturating_add(streak_bonus(state, base, bonus_percent));
    state.points = state.points.saturating_add(earned);
    earned
}

/// Whole bonus points for `base` points at `percent`; the fraction stays in
/// `state.bonus_remainder`.
fn streak_bonus(state: &mut PetState, base: u64, percent: u32) -> u64 {
    let total = u128::from(state.bonus_remainder) + u128::from(base) * u128::from(percent);
    state.bonus_remainder = u64::try_from(total % 100).unwrap_or(0);
    u64::try_from(total / 100).unwrap_or(u64::MAX)
}

fn token_points(state: &mut PetState, rules: &Rules, usage: &TokenUsage) -> u64 {
    let weighted = u128::from(usage.input) * u128::from(rules.input_weight)
        + u128::from(usage.output) * u128::from(rules.output_weight)
        + u128::from(usage.cache_write) * u128::from(rules.cache_write_weight)
        + u128::from(usage.cache_read) * u128::from(rules.cache_read_weight);
    if weighted > 0 {
        // Token flow is not a gap: it restarts the break countdown, but only
        // input grows the streak.
        state.away_ms = 0;
    }
    let divisor =
        u128::from(rules.tokens_per_point.max(1)) * u128::from(rules.token_weight_scale.max(1));
    let total = u128::from(state.token_remainder) + weighted;
    state.token_remainder = u64::try_from(total % divisor).unwrap_or(0);
    u64::try_from(total / divisor).unwrap_or(u64::MAX)
}

fn activity_points(state: &mut PetState, rules: &Rules, elapsed_ms: i64, idle_ms: u64) -> u64 {
    let elapsed = u64::try_from(elapsed_ms)
        .unwrap_or(0)
        .min(rules.max_activity_sample_ms);
    if idle_ms >= rules.idle_threshold_ms {
        state.away_ms = state
            .away_ms
            .saturating_add(elapsed)
            .min(rules.streak_break_ms);
        if state.away_ms >= rules.streak_break_ms {
            state.streak_ms = 0;
        }
        return 0;
    }
    state.streak_ms = state.streak_ms.saturating_add(elapsed);
    state.away_ms = idle_ms;
    let per_point = rules.active_ms_per_point.max(1);
    let total = state.active_remainder_ms.saturating_add(elapsed);
    state.active_remainder_ms = total % per_point;
    total / per_point
}

/// Why a care action was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionError {
    InsufficientPoints { required: u64, available: u64 },
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InsufficientPoints {
                required,
                available,
            } => {
                write!(f, "not enough points: need {required}, have {available}")
            }
        }
    }
}

impl std::error::Error for ActionError {}

/// Result of a successful care action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionOutcome {
    pub level: u32,
    pub leveled_up: bool,
}

/// Spends points to restore hunger.
pub fn feed(state: &mut PetState, rules: &Rules) -> Result<ActionOutcome, ActionError> {
    care(state, rules, Need::Hunger, rules.feed)
}

/// Spends points to restore happiness.
pub fn play(state: &mut PetState, rules: &Rules) -> Result<ActionOutcome, ActionError> {
    care(state, rules, Need::Happiness, rules.play)
}

/// Spends points to restore energy.
pub fn rest(state: &mut PetState, rules: &Rules) -> Result<ActionOutcome, ActionError> {
    care(state, rules, Need::Energy, rules.rest)
}

/// Spent points become XP. On refusal the state is left untouched.
fn care(
    state: &mut PetState,
    rules: &Rules,
    need: Need,
    action: ActionRule,
) -> Result<ActionOutcome, ActionError> {
    if state.points < action.cost_points {
        return Err(ActionError::InsufficientPoints {
            required: action.cost_points,
            available: state.points,
        });
    }
    let level_before = state.level(rules);
    state.points -= action.cost_points;
    state.xp = state.xp.saturating_add(action.cost_points);

    let max = u64::from(rules.need_max) * NEED_SCALE;
    let value = state.need_ticks_mut(need);
    *value = value
        .saturating_add(u64::from(action.gain) * NEED_SCALE)
        .min(max);

    let level = state.level(rules);
    Ok(ActionOutcome {
        level,
        leveled_up: level > level_before,
    })
}
