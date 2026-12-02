//! Host-side pieces of the desktop pet that do not depend on any UI: data
//! directory resolution, crash-safe state files, the single-instance lock, the
//! startup sequence (including the offline catch-up), the engine thread, the
//! sensor thread and the windowless `--diagnose` run.

pub mod diagnose;
pub mod engine;
pub mod instance_lock;
pub mod paths;
pub mod sensors;
pub mod startup;
pub mod store;

pub use engine::{
    ActionRecord, CareAction, Command, Engine, EngineConfig, EngineHandle, Message, ProviderScan,
    ProviderState, Runtime, RuntimeConfig, SensorEvent, Snapshot, SnapshotCell, StorageStatus,
};
pub use sensors::{SensorConfig, SensorSink, SensorWorker};
