//! Tunable game rules. Every provisional value lives here.

/// Cost and effect of one care action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionRule {
    /// Points spent (each spent point also becomes one XP).
    pub cost_points: u64,
    /// Need units restored, capped at [`Rules::need_max`].
    pub gain: u32,
}

/// The full rule set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    /// Upper bound of every need, in whole units.
    pub need_max: u32,
    /// Need units lost per hour.
    pub hunger_decay_per_hour: u32,
    pub happiness_decay_per_hour: u32,
    pub energy_decay_per_hour: u32,
    /// Longest span (milliseconds) a single `advance` call may account for.
    pub offline_cap_ms: u64,

    /// Token weights are expressed in `1 / token_weight_scale` units
    /// (scale 10 + weight 1 = one tenth).
    pub token_weight_scale: u32,
    pub input_weight: u32,
    pub output_weight: u32,
    pub cache_write_weight: u32,
    pub cache_read_weight: u32,
    /// Weighted tokens needed for one point.
    pub tokens_per_point: u32,

    /// Active milliseconds needed for one point.
    pub active_ms_per_point: u64,
    /// OS idle time (milliseconds) at which the user counts as idle.
    pub idle_threshold_ms: u64,
    /// Longest span (milliseconds) a single activity sample may credit. Longer
    /// spans (e.g. the first sample after the machine slept) are truncated to
    /// this value, so samplers should poll at least this often.
    pub max_activity_sample_ms: u64,

    /// Input-free time (milliseconds) after which the activity streak resets.
    /// Time with token flow does not count: see [`crate::apply`].
    pub streak_break_ms: u64,
    /// How long before the break (milliseconds) the streak counts as at risk.
    pub streak_warn_ms: u64,
    /// Streak multiplier tiers as `(streak_ms, bonus_percent)`: once the streak
    /// reaches `streak_ms`, earned points get `bonus_percent` extra. The
    /// highest reached tier applies, so the last one is the cap.
    pub streak_tiers: Vec<(u64, u32)>,

    pub feed: ActionRule,
    pub play: ActionRule,
    pub rest: ActionRule,

    /// XP needed to leave level `N` is `level_xp_step * N`; levels start at 1.
    pub level_xp_step: u64,
}

const HOUR_MS: u64 = 3_600_000;

impl Default for Rules {
    fn default() -> Self {
        Self {
            need_max: 100,
            hunger_decay_per_hour: 4,
            happiness_decay_per_hour: 3,
            energy_decay_per_hour: 2,
            offline_cap_ms: 48 * HOUR_MS,

            token_weight_scale: 10,
            input_weight: 10,
            output_weight: 10,
            cache_write_weight: 10,
            cache_read_weight: 1,
            tokens_per_point: 1_000,

            active_ms_per_point: 60_000,
            idle_threshold_ms: 60_000,
            max_activity_sample_ms: 60_000,

            streak_break_ms: 300_000,
            streak_warn_ms: 60_000,
            streak_tiers: vec![(900_000, 25), (1_800_000, 50), (3_600_000, 100)],

            feed: ActionRule {
                cost_points: 10,
                gain: 20,
            },
            play: ActionRule {
                cost_points: 10,
                gain: 20,
            },
            rest: ActionRule {
                cost_points: 10,
                gain: 20,
            },

            level_xp_step: 100,
        }
    }
}
