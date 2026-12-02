//! Signal sources for the desktop pet.
//!
//! Currently this is the OS idle-time source ([`idle`]): it asks the operating
//! system how long the user has been away, and never listens to individual
//! keyboard or mouse events (ADR-003: no hooks, no extra permissions).

pub mod idle;

pub use idle::{
    ActivityMeter, ActivityStatus, IdleClock, IdleError, IdleKind, IdleSource, Observation,
    UnavailableSource, system_idle_source,
};
