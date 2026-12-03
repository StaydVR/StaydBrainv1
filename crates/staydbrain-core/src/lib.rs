pub mod audit;
pub mod config;
pub mod db;
mod error;
pub mod fs;
pub mod markdown;
pub mod retrieval;
pub mod security;
pub mod wire;

pub use error::{Error, Result};
mod brain;
mod obsidian;
pub use brain::{Brain, CaptureOptions, CaptureStatus, REPORT_NAMESPACE, Runtime};
mod archive;
mod doctor;
pub mod dream;
mod evidence;
pub mod nightly;
pub use nightly::{
    FakeOpsAdapter, Meeting, RepairPolicy, Snapshot, SourceAdapter, VerifiedFact, next_run,
    nightly_sync, repair_easy, run_nightly,
};
