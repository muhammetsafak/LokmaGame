use pet_core::{
    ActionError, Event, Mood, NEED_SCALE, Need, PetState, Rules, StreakPhase, TokenUsage, advance,
    apply, feed, play, rest,
};

const HOUR_MS: i64 = 3_600_000;

fn fresh() -> (PetState, Rules) {
    let rules = Rules::default();
    (PetState::new(&rules), rules)
}

fn with_points(points: u64) -> (PetState, Rules) {
    let (mut state, rules) = fresh();
    state.points = points;
    (state, rules)
}

fn tokens(input: u64, output: u64, cache_write: u64, cache_read: u64) -> Event {
    Event::TokenUsage(TokenUsage {
        input,
        output,
        cache_write,
        cache_read,
    })
}

// --- advance ---------------------------------------------------------------

#[test]
fn new_pet_is_full_and_content() {
    let (state, rules) = fresh();
    assert_eq!(state.need(Need::Hunger), 100);
    assert_eq!(state.need(Need::Happiness), 100);
    assert_eq!(state.need(Need::Energy), 100);
    assert_eq!(state.mood(), Mood::Content);
    assert_eq!(state.level(&rules), 1);
}

#[test]
fn needs_decay_at_the_default_hourly_rates() {
    let (mut state, rules) = fresh();
    advance(&mut state, &rules, 2 * HOUR_MS);
    assert_eq!(state.need(Need::Hunger), 92);
    assert_eq!(state.need(Need::Happiness), 94);
    assert_eq!(state.need(Need::Energy), 96);
}

#[test]
fn advance_is_additive_over_split_spans() {
    let rules = Rules::default();
    for (dt, split) in [
        (HOUR_MS, 1_800_000),
        (7 * HOUR_MS + 12_345, 3 * HOUR_MS + 1),
        (999, 500),
        (10 * HOUR_MS + 1, 1),
    ] {
        let mut whole = PetState::new(&rules);
        advance(&mut whole, &rules, dt);

        let mut parts = PetState::new(&rules);
        advance(&mut parts, &rules, split);
        advance(&mut parts, &rules, dt - split);

        assert_eq!(whole, parts, "dt={dt} split={split}");
    }
}

#[test]
fn halves_equal_the_whole() {
    let rules = Rules::default();
    let dt = 5 * HOUR_MS;
    let mut whole = PetState::new(&rules);
    advance(&mut whole, &rules, dt);

    let mut halves = PetState::new(&rules);
    advance(&mut halves, &rules, dt / 2);
    advance(&mut halves, &rules, dt / 2);

    assert_eq!(whole, halves);
}

#[test]
fn spans_beyond_48_hours_count_as_48_hours() {
    // Slow decay so the cap, not the floor at zero, decides the result.
    let rules = Rules {
        hunger_decay_per_hour: 1,
        happiness_decay_per_hour: 1,
        energy_decay_per_hour: 1,
        ..Rules::default()
    };

    let mut capped = PetState::new(&rules);
    advance(&mut capped, &rules, 48 * HOUR_MS);
    assert_eq!(capped.need(Need::Hunger), 52);

    for long in [48 * HOUR_MS + 1, 100 * HOUR_MS, i64::MAX] {
        let mut state = PetState::new(&rules);
        advance(&mut state, &rules, long);
        assert_eq!(state, capped, "span={long}");
    }
}

#[test]
fn default_rules_after_the_cap_leave_pet_sad_but_not_fully_drained() {
    let (mut state, rules) = fresh();
    advance(&mut state, &rules, 1000 * HOUR_MS);
    // 48 h at 4/h and 3/h empties hunger and happiness; energy (2/h) keeps 4.
    assert_eq!(state.need(Need::Hunger), 0);
    assert_eq!(state.need(Need::Happiness), 0);
    assert_eq!(state.need(Need::Energy), 4);
    assert_eq!(state.mood(), Mood::Sad);
}

#[test]
fn negative_span_changes_nothing() {
    let (mut state, rules) = fresh();
    advance(&mut state, &rules, HOUR_MS);
    let before = state.clone();
    advance(&mut state, &rules, -HOUR_MS);
    advance(&mut state, &rules, i64::MIN);
    assert_eq!(state, before);
}

// --- points ----------------------------------------------------------------

#[test]
fn token_weights_cache_read_at_one_tenth() {
    let (mut state, rules) = fresh();
    assert_eq!(apply(&mut state, &rules, &tokens(1_000, 0, 0, 0)), 1);
    assert_eq!(apply(&mut state, &rules, &tokens(0, 1_000, 0, 0)), 1);
    assert_eq!(apply(&mut state, &rules, &tokens(0, 0, 1_000, 0)), 1);
    // 10_000 cache-read tokens weigh 1_000.
    assert_eq!(apply(&mut state, &rules, &tokens(0, 0, 0, 10_000)), 1);
    assert_eq!(apply(&mut state, &rules, &tokens(0, 0, 0, 9_999)), 0);
    assert_eq!(state.points, 4);
}

#[test]
fn token_fractions_carry_over_without_loss() {
    let (mut state, rules) = fresh();
    assert_eq!(apply(&mut state, &rules, &tokens(500, 0, 0, 0)), 0);
    assert_eq!(apply(&mut state, &rules, &tokens(0, 400, 0, 0)), 0);
    // 500 + 400 + 100 = 1_000 weighted tokens.
    assert_eq!(apply(&mut state, &rules, &tokens(0, 0, 100, 0)), 1);
    assert_eq!(state.points, 1);
    assert_eq!(state.token_remainder, 0);

    // 9_999 cache-read tokens leave 999.9 weighted; one more completes it.
    assert_eq!(apply(&mut state, &rules, &tokens(0, 0, 0, 9_999)), 0);
    assert_eq!(apply(&mut state, &rules, &tokens(0, 0, 0, 1)), 1);
}

#[test]
fn token_counts_cannot_overflow() {
    let (mut state, rules) = fresh();
    apply(
        &mut state,
        &rules,
        &tokens(u64::MAX, u64::MAX, u64::MAX, u64::MAX),
    );
    apply(
        &mut state,
        &rules,
        &tokens(u64::MAX, u64::MAX, u64::MAX, u64::MAX),
    );
    assert!(state.points > 0);
}

#[test]
fn active_minutes_earn_one_point_each() {
    let (mut state, rules) = fresh();
    let sample = |elapsed_ms, idle_ms| Event::ActivitySample {
        elapsed_ms,
        idle_ms,
    };
    assert_eq!(apply(&mut state, &rules, &sample(30_000, 0)), 0);
    assert_eq!(apply(&mut state, &rules, &sample(30_000, 5_000)), 1);
    assert_eq!(apply(&mut state, &rules, &sample(60_000, 59_999)), 1);
    assert_eq!(apply(&mut state, &rules, &sample(60_000, 0)), 1);
    assert_eq!(state.points, 3);
}

#[test]
fn long_activity_sample_is_truncated_to_the_maximum() {
    // 8 hours of wall time since the last sample (machine slept), fresh input.
    let (mut state, rules) = fresh();
    let woke_up = Event::ActivitySample {
        elapsed_ms: 8 * HOUR_MS,
        idle_ms: 0,
    };
    assert_eq!(apply(&mut state, &rules, &woke_up), 1);
    assert_eq!(state.active_remainder_ms, 0);

    // A wider cap is honoured.
    let wide = Rules {
        max_activity_sample_ms: 300_000,
        ..Rules::default()
    };
    let mut state = PetState::new(&wide);
    assert_eq!(apply(&mut state, &wide, &woke_up), 5);
}

#[test]
fn sixty_seconds_without_input_is_idle() {
    let (mut state, rules) = fresh();
    let idle = Event::ActivitySample {
        elapsed_ms: 600_000,
        idle_ms: 60_000,
    };
    assert_eq!(apply(&mut state, &rules, &idle), 0);
    assert_eq!(state.points, 0);
    assert_eq!(state.active_remainder_ms, 0);
}

#[test]
fn negative_activity_span_earns_nothing() {
    let (mut state, rules) = fresh();
    let sample = Event::ActivitySample {
        elapsed_ms: -60_000,
        idle_ms: 0,
    };
    assert_eq!(apply(&mut state, &rules, &sample), 0);
    assert_eq!(state, PetState::new(&rules));
}

// --- care actions ----------------------------------------------------------

#[test]
fn feed_spends_ten_points_for_twenty_hunger() {
    let (mut state, rules) = with_points(10);
    advance(&mut state, &rules, 10 * HOUR_MS); // hunger 100 -> 60
    assert_eq!(state.need(Need::Hunger), 60);

    let outcome = feed(&mut state, &rules).expect("enough points");
    assert_eq!(state.need(Need::Hunger), 80);
    assert_eq!(state.points, 0);
    assert_eq!(state.xp, 10);
    assert!(!outcome.leveled_up);
}

#[test]
fn feed_is_rejected_without_enough_points_and_changes_nothing() {
    let (mut state, rules) = with_points(9);
    advance(&mut state, &rules, 10 * HOUR_MS);
    let before = state.clone();

    let err = feed(&mut state, &rules).unwrap_err();
    assert_eq!(
        err,
        ActionError::InsufficientPoints {
            required: 10,
            available: 9
        }
    );
    assert_eq!(state, before);
    assert_eq!(err.to_string(), "not enough points: need 10, have 9");
}

#[test]
fn needs_never_exceed_the_maximum() {
    let (mut state, rules) = with_points(10);
    feed(&mut state, &rules).unwrap();
    assert_eq!(state.need(Need::Hunger), 100);
    assert_eq!(state.hunger, 100 * NEED_SCALE);
}

#[test]
fn play_and_rest_restore_their_own_need() {
    let (mut state, rules) = with_points(20);
    advance(&mut state, &rules, 20 * HOUR_MS); // 20 / 40 / 60

    play(&mut state, &rules).unwrap();
    rest(&mut state, &rules).unwrap();

    assert_eq!(state.need(Need::Hunger), 20);
    assert_eq!(state.need(Need::Happiness), 60);
    assert_eq!(state.need(Need::Energy), 80);
    assert_eq!(state.points, 0);
}

// --- levels ----------------------------------------------------------------

#[test]
fn level_thresholds_follow_one_hundred_times_n() {
    let (mut state, rules) = fresh();
    // Cumulative XP needed to reach level 2, 3, 4, 5: 100, 300, 600, 1000.
    for (xp, level) in [
        (0, 1),
        (99, 1),
        (100, 2),
        (299, 2),
        (300, 3),
        (599, 3),
        (600, 4),
        (999, 4),
        (1_000, 5),
    ] {
        state.xp = xp;
        assert_eq!(state.level(&rules), level, "xp={xp}");
    }
}

#[test]
fn level_progress_reports_position_inside_the_level() {
    let (mut state, rules) = fresh();
    state.xp = 150;
    let progress = state.level_progress(&rules);
    assert_eq!(progress.level, 2);
    assert_eq!(progress.xp_into_level, 50);
    assert_eq!(progress.xp_for_next_level, 200);
}

#[test]
fn level_is_safe_for_extreme_xp() {
    let (mut state, rules) = fresh();
    state.xp = u64::MAX;
    assert!(state.level(&rules) > 1);
}

#[test]
fn spending_the_hundredth_point_levels_up() {
    let (mut state, rules) = with_points(100);
    let mut leveled = Vec::new();
    for _ in 0..10 {
        leveled.push(feed(&mut state, &rules).unwrap().leveled_up);
    }
    assert_eq!(leveled.iter().filter(|up| **up).count(), 1);
    assert!(leveled[9], "level-up happens on the tenth feeding");
    assert_eq!(state.xp, 100);
    assert_eq!(state.level(&rules), 2);
}

// --- neglect ---------------------------------------------------------------

#[test]
fn empty_need_makes_the_pet_sad_but_it_keeps_earning() {
    let (mut state, rules) = fresh();
    advance(&mut state, &rules, 25 * HOUR_MS); // hunger 4/h -> 0
    assert_eq!(state.need(Need::Hunger), 0);
    assert_eq!(state.mood(), Mood::Sad);

    assert_eq!(apply(&mut state, &rules, &tokens(10_000, 0, 0, 0)), 10);
    assert_eq!(state.points, 10);

    feed(&mut state, &rules).unwrap();
    assert!(state.need(Need::Hunger) > 0);
    assert_eq!(state.mood(), Mood::Content);
}

// --- activity streak ---------------------------------------------------------

const SAMPLE_MS: i64 = 5_000;
const MINUTE_MS: u64 = 60_000;

fn sample(elapsed_ms: i64, idle_ms: u64) -> Event {
    Event::ActivitySample {
        elapsed_ms,
        idle_ms,
    }
}

/// A fresh pet holding a streak of `streak_ms`.
fn with_streak(streak_ms: u64) -> (PetState, Rules) {
    let (mut state, rules) = fresh();
    state.streak_ms = streak_ms;
    (state, rules)
}

/// Feeds 5 s samples whose idle time runs from `from_idle_ms` up to and
/// including `to_idle_ms`, like a sampler watching a user who stopped typing.
fn idle_run(state: &mut PetState, rules: &Rules, from_idle_ms: u64, to_idle_ms: u64) {
    let mut idle_ms = from_idle_ms;
    while idle_ms <= to_idle_ms {
        apply(state, rules, &sample(SAMPLE_MS, idle_ms));
        idle_ms += SAMPLE_MS as u64;
    }
}

#[test]
fn a_new_pet_has_no_streak() {
    let (state, rules) = fresh();
    assert_eq!(
        (state.streak_ms, state.away_ms, state.bonus_remainder),
        (0, 0, 0)
    );
    let status = state.streak_status(&rules);
    assert_eq!(status.streak_ms, 0);
    assert_eq!(status.bonus_percent, 0);
    assert_eq!(status.next_tier_ms, Some(900_000));
    assert_eq!(status.phase, StreakPhase::Steady);
}

#[test]
fn input_active_time_grows_the_streak_and_idle_time_does_not() {
    let (mut state, rules) = fresh();
    apply(&mut state, &rules, &sample(5_000, 0));
    apply(&mut state, &rules, &sample(5_000, 59_999));
    assert_eq!(state.streak_ms, 10_000);
    apply(&mut state, &rules, &sample(5_000, 60_000));
    assert_eq!(state.streak_ms, 10_000);
}

#[test]
fn a_long_sample_grows_the_streak_by_at_most_the_sample_cap() {
    let (mut state, rules) = fresh();
    apply(&mut state, &rules, &sample(3_600_000, 0));
    assert_eq!(state.streak_ms, rules.max_activity_sample_ms);
    apply(&mut state, &rules, &sample(-5_000, 0));
    assert_eq!(state.streak_ms, rules.max_activity_sample_ms);
}

#[test]
fn the_streak_survives_295_seconds_of_idleness_and_breaks_at_300() {
    let (mut state, rules) = with_streak(20 * MINUTE_MS);
    // The user's last input was at idle 0; samples then watch the idle time grow.
    apply(&mut state, &rules, &sample(SAMPLE_MS, 0));
    idle_run(&mut state, &rules, 5_000, 295_000);
    assert_eq!(state.away_ms, 295_000);
    // Idle readings below the 60 s threshold still count as input-active time:
    // the initial sample plus the samples at idle 5 s..55 s.
    assert_eq!(state.streak_ms, 20 * MINUTE_MS + 12 * SAMPLE_MS as u64);

    apply(&mut state, &rules, &sample(SAMPLE_MS, 300_000));
    assert_eq!(state.streak_ms, 0);
    assert_eq!(state.away_ms, 300_000);
}

#[test]
fn the_streak_is_at_risk_from_240_seconds_of_idleness() {
    let (mut state, rules) = with_streak(20 * MINUTE_MS);
    apply(&mut state, &rules, &sample(SAMPLE_MS, 0));
    assert_eq!(state.streak_status(&rules).phase, StreakPhase::Steady);

    idle_run(&mut state, &rules, 5_000, 55_000);
    assert_eq!(state.streak_status(&rules).phase, StreakPhase::Steady);
    idle_run(&mut state, &rules, 60_000, 235_000);
    assert_eq!(state.away_ms, 235_000);
    assert_eq!(state.streak_status(&rules).phase, StreakPhase::Counting);
    idle_run(&mut state, &rules, 240_000, 240_000);
    assert_eq!(state.streak_status(&rules).phase, StreakPhase::AtRisk);
    idle_run(&mut state, &rules, 245_000, 295_000);
    assert_eq!(state.streak_status(&rules).phase, StreakPhase::AtRisk);
    idle_run(&mut state, &rules, 300_000, 300_000);
    assert_eq!(state.streak_status(&rules).phase, StreakPhase::Away);
}

#[test]
fn a_token_event_while_idle_resets_the_countdown_without_growing_the_streak() {
    let (mut state, rules) = with_streak(20 * MINUTE_MS);
    apply(&mut state, &rules, &sample(SAMPLE_MS, 0));
    idle_run(&mut state, &rules, 5_000, 200_000);
    assert_eq!(state.away_ms, 200_000);
    let streak_before = state.streak_ms;

    apply(&mut state, &rules, &tokens(1, 0, 0, 0));
    assert_eq!(state.away_ms, 0);
    assert_eq!(state.streak_ms, streak_before);
    assert_eq!(state.streak_status(&rules).phase, StreakPhase::Steady);

    // 295 s after the event the streak is intact, 300 s after it is gone.
    let mut idle_ms = 205_000;
    for _ in 0..59 {
        apply(&mut state, &rules, &sample(SAMPLE_MS, idle_ms));
        idle_ms += SAMPLE_MS as u64;
    }
    assert_eq!(state.away_ms, 295_000);
    assert_eq!(state.streak_ms, streak_before);
    apply(&mut state, &rules, &sample(SAMPLE_MS, idle_ms));
    assert_eq!(state.away_ms, 300_000);
    assert_eq!(state.streak_ms, 0);
}

#[test]
fn a_token_event_with_no_weighted_tokens_does_not_reset_the_countdown() {
    let (mut state, rules) = fresh();
    state.away_ms = 120_000;
    apply(&mut state, &rules, &tokens(0, 0, 0, 0));
    assert_eq!(state.away_ms, 120_000);
}

#[test]
fn bonus_percent_follows_the_tier_boundaries() {
    let (mut state, rules) = fresh();
    for (streak_ms, percent) in [
        (0, 0),
        (899_999, 0),
        (900_000, 25),
        (1_799_999, 25),
        (1_800_000, 50),
        (3_599_999, 50),
        (3_600_000, 100),
        (36_000_000, 100),
    ] {
        state.streak_ms = streak_ms;
        assert_eq!(
            state.streak_status(&rules).bonus_percent,
            percent,
            "streak_ms={streak_ms}"
        );
    }
}

#[test]
fn next_tier_is_the_streak_value_where_the_next_multiplier_starts() {
    let (mut state, rules) = fresh();
    for (streak_ms, next) in [
        (0, Some(900_000)),
        (900_000, Some(1_800_000)),
        (1_800_000, Some(3_600_000)),
        (3_600_000, None),
    ] {
        state.streak_ms = streak_ms;
        assert_eq!(state.streak_status(&rules).next_tier_ms, next);
    }
}

#[test]
fn the_bonus_fraction_carries_over_between_events() {
    let (mut state, rules) = with_streak(30 * MINUTE_MS); // x1.5
    // 1000 weighted tokens = 1 base point; the half bonus point is carried.
    assert_eq!(apply(&mut state, &rules, &tokens(1_000, 0, 0, 0)), 1);
    assert_eq!(state.bonus_remainder, 50);
    assert_eq!(apply(&mut state, &rules, &tokens(1_000, 0, 0, 0)), 2);
    assert_eq!(state.bonus_remainder, 0);
    assert_eq!(state.points, 3);
}

#[test]
fn the_bonus_applies_to_activity_points_too() {
    let (mut state, rules) = with_streak(60 * MINUTE_MS); // x2
    state.active_remainder_ms = 55_000;
    // 5 s completes the minute: 1 base + 1 bonus point.
    assert_eq!(apply(&mut state, &rules, &sample(5_000, 0)), 2);
}

#[test]
fn the_bonus_uses_the_multiplier_from_before_the_event() {
    let (mut state, rules) = with_streak(900_000 - 5_000);
    state.active_remainder_ms = 55_000;
    // This sample lifts the streak into x1.25, but pays at the old (zero) rate.
    assert_eq!(apply(&mut state, &rules, &sample(5_000, 0)), 1);
    assert_eq!(state.streak_status(&rules).bonus_percent, 25);
    assert_eq!(state.bonus_remainder, 0);

    // The next point-earning event pays 25 %: four base points earn one bonus.
    assert_eq!(apply(&mut state, &rules, &tokens(4_000, 0, 0, 0)), 5);
}

#[test]
fn no_streak_means_no_bonus_and_no_remainder() {
    let (mut state, rules) = fresh();
    assert_eq!(apply(&mut state, &rules, &tokens(10_000, 0, 0, 0)), 10);
    assert_eq!(state.bonus_remainder, 0);
}

#[test]
fn without_samples_the_streak_does_not_change() {
    let (mut state, rules) = with_streak(20 * MINUTE_MS);
    state.away_ms = 100_000;
    let before = state.clone();
    // A lock, sleep or unreadable sensor sends no sample; time passing alone
    // (needs decay) leaves the streak fields alone.
    advance(&mut state, &rules, 10 * HOUR_MS);
    assert_eq!(
        (state.streak_ms, state.away_ms, state.bonus_remainder),
        (before.streak_ms, before.away_ms, before.bonus_remainder)
    );
    // A zero-length idle sample is a no-op for the streak too.
    apply(&mut state, &rules, &sample(0, 200_000));
    assert_eq!(state.away_ms, 100_000);
}

#[test]
fn away_ms_is_capped_so_idle_samples_stop_changing_the_state() {
    let (mut state, rules) = with_streak(20 * MINUTE_MS);
    idle_run(&mut state, &rules, 5_000, 400_000);
    assert_eq!(state.streak_ms, 0);
    assert_eq!(state.away_ms, rules.streak_break_ms);

    let settled = state.clone();
    for _ in 0..100 {
        apply(&mut state, &rules, &sample(SAMPLE_MS, 900_000));
    }
    assert_eq!(state, settled);
}

#[test]
fn input_after_a_break_starts_a_new_streak() {
    let (mut state, rules) = with_streak(20 * MINUTE_MS);
    idle_run(&mut state, &rules, 5_000, 400_000);
    apply(&mut state, &rules, &sample(SAMPLE_MS, 0));
    assert_eq!(state.streak_ms, SAMPLE_MS as u64);
    assert_eq!(state.away_ms, 0);
    assert_eq!(state.streak_status(&rules).bonus_percent, 0);
}
