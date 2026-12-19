//! Backend trait and the Claude Code and Codex adapters for secondo.
//!
//! This crate drives the agent CLIs. It never prints: callers decide what to
//! show. The first piece is [`probe`], the free check behind the
//! `secondo_backends` tool and `secondo doctor`.

pub mod ask;
mod backend;
mod claude;
mod codex;
pub mod commands;
pub mod findings;
mod probe;
mod run;

pub use backend::{Backend, Capabilities, ClaudeBackend, CodexBackend, backend};
pub use probe::{
    Auth, AuthState, BackendKind, Probe, ProbeConfig, VersionStatus, executable, probe, probe_all,
    read_version,
};
