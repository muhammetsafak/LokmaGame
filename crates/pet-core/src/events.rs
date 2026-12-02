//! External signals the host feeds into the core.

/// Raw token counts reported by one usage record of an AI tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    pub cache_write: u64,
    pub cache_read: u64,
}

/// A point-earning signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Token consumption observed in an AI tool's local records.
    TokenUsage(TokenUsage),
    /// One activity sample: `elapsed_ms` since the previous sample and the
    /// OS-reported idle time at sampling. The span counts as active time only
    /// if `idle_ms` is below [`crate::Rules::idle_threshold_ms`]. A negative
    /// `elapsed_ms` (clock went backwards) counts as zero, and a span longer
    /// than [`crate::Rules::max_activity_sample_ms`] is truncated to it, so a
    /// sampler must poll at least that often to lose no active time.
    ActivitySample { elapsed_ms: i64, idle_ms: u64 },
}
