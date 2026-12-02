//! Host-side pieces of the desktop pet that do not depend on any UI: data
//! directory resolution, crash-safe state files, the single-instance lock and
//! the startup sequence (including the offline catch-up).

pub mod instance_lock;
pub mod paths;
pub mod startup;
pub mod store;
