//! Job supervisor, state database and result envelope for secondo.
//!
//! This crate never prints: callers decide what to show.

pub mod db;
pub mod envelope;
mod process;
pub mod supervisor;

pub use envelope::{
    Envelope, ErrorCode, ErrorInfo, JobInfo, JobState, NextStep, Resolved, SessionInfo, Usage,
};
pub use process::ProcessSpec;
pub use supervisor::{
    Exit, JobRequest, OutputParser, Parsed, StopReason, Supervisor, SupervisorConfig,
    default_state_dir, home_dir, job_dir,
};
