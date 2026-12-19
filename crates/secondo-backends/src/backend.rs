//! The backend trait: what secondo needs from an agent CLI. Delegate and any
//! later backend plug in here.

use std::future::Future;
use std::pin::Pin;

use crate::ask::{AskJob, AskRequest, NativeReviewRequest};
use crate::probe::{BackendKind, Probe, ProbeConfig};

/// What a backend supports, so callers ask instead of naming a CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// A built-in reviewer secondo can run (`codex exec review`).
    pub native_review: bool,
    /// Named config profiles.
    pub profiles: bool,
    /// A JSON Schema the final answer must match.
    pub output_schema: bool,
    /// Continuing an earlier session.
    pub resume: bool,
}

/// An agent CLI secondo can run.
pub trait Backend: Send + Sync {
    /// Which CLI.
    fn kind(&self) -> BackendKind;
    /// What it supports.
    fn capabilities(&self) -> Capabilities;
    /// The free check: installed, version, sign-in.
    fn probe<'a>(
        &'a self,
        config: &'a ProbeConfig,
    ) -> Pin<Box<dyn Future<Output = Probe> + Send + 'a>> {
        Box::pin(crate::probe::probe(self.kind(), config))
    }
    /// A job in a new session. `req.resume` is ignored.
    fn start(&self, req: AskRequest) -> AskJob;
    /// A job that continues `session`.
    fn resume(&self, req: AskRequest, session: &str) -> AskJob;
    /// The built-in reviewer, when [`Capabilities::native_review`] is set.
    fn native_review(&self, req: NativeReviewRequest) -> Option<AskJob> {
        let _ = req;
        None
    }
}

/// Claude Code.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClaudeBackend;

impl Backend for ClaudeBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Claude
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            native_review: false,
            profiles: false,
            output_schema: true,
            resume: true,
        }
    }
    fn start(&self, mut req: AskRequest) -> AskJob {
        req.resume = None;
        crate::ask::claude_job(req)
    }
    fn resume(&self, mut req: AskRequest, session: &str) -> AskJob {
        req.resume = Some(session.to_string());
        crate::ask::claude_job(req)
    }
}

/// Codex.
#[derive(Debug, Clone, Copy, Default)]
pub struct CodexBackend;

impl Backend for CodexBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Codex
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            native_review: true,
            profiles: true,
            output_schema: true,
            resume: true,
        }
    }
    fn start(&self, mut req: AskRequest) -> AskJob {
        req.resume = None;
        crate::ask::codex_job(req)
    }
    fn resume(&self, mut req: AskRequest, session: &str) -> AskJob {
        req.resume = Some(session.to_string());
        crate::ask::codex_job(req)
    }
    fn native_review(&self, req: NativeReviewRequest) -> Option<AskJob> {
        Some(crate::ask::codex_native_review(req))
    }
}

/// The implementation for `kind`.
pub fn backend(kind: BackendKind) -> &'static dyn Backend {
    match kind {
        BackendKind::Claude => &ClaudeBackend,
        BackendKind::Codex => &CodexBackend,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_maps_to_its_backend() {
        for kind in [BackendKind::Claude, BackendKind::Codex] {
            assert_eq!(backend(kind).kind(), kind);
        }
        assert!(backend(BackendKind::Codex).capabilities().native_review);
        assert!(!backend(BackendKind::Claude).capabilities().native_review);
        assert!(!backend(BackendKind::Claude).capabilities().profiles);
    }
}
