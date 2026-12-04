//! Pure game rules for the desktop pet.
//!
//! This crate performs no IO, never reads a clock and knows nothing about the
//! UI. Time and external signals arrive as plain parameters, and every
//! tunable value lives in [`Rules`].
//!
//! All fractional quantities are tracked in integers (see
//! [`state::NEED_SCALE`] and the remainder fields of [`PetState`]) so that
//! splitting a time span into several `advance` calls gives exactly the same
//! result as a single call.

pub mod engine;
pub mod events;
pub mod rules;
pub mod state;

pub use engine::{ActionError, ActionOutcome, advance, apply, feed, play, rest};
pub use events::{Event, TokenUsage};
pub use rules::{ActionRule, Rules};
pub use state::{LevelProgress, Mood, NEED_SCALE, Need, PetState, StreakPhase, StreakStatus};
