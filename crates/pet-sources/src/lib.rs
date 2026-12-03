//! Signal sources for the desktop pet.
//!
//! - OS idle time ([`idle`]): it asks the operating system how long the user
//!   has been away, and never listens to individual keyboard or mouse events
//!   (no hooks, no extra permissions).
//! - AI token usage ([`usage`]): periodic scans of the local records of AI
//!   coding tools, counting tokens only.

pub mod idle;
pub mod usage;

pub use idle::{
    ActivityMeter, ActivityStatus, IdleClock, IdleError, IdleKind, IdleSource, Observation,
    UnavailableSource, system_idle_source,
};
pub use usage::{
    CLAUDE_CODE_PROVIDER_NAME, CODEX_PROVIDER_NAME, ClaudeCodeProvider, CodexProvider,
    CursorStateError, ProviderStatus, ScanReport, UsageProvider, system_usage_providers,
};
