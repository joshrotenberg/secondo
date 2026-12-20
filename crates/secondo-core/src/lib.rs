//! Job supervisor, state database and result envelope for secondo.
//!
//! This crate never prints: callers decide what to show.

pub mod db;
pub mod envelope;
pub mod git;
mod host;
mod process;
pub mod supervisor;

pub use envelope::{
    Envelope, ErrorCode, ErrorInfo, JobInfo, JobState, NextStep, Resolved, SessionInfo, Skipped,
    Usage,
};
pub use host::{
    alive, ancestors, kill_group, parent_pid, quick_start_time, running, start_time, stop_group,
};
pub use process::ProcessSpec;
pub use supervisor::{
    AfterRun, ClaimLock, Cleanup, Collected, Exit, JobRequest, OnFinish, OrphanCollector,
    OutputParser, Parsed, StopReason, Supervisor, SupervisorConfig, check_job_id,
    default_state_dir, home_dir, job_dir,
};
