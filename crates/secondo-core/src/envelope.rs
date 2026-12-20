//! The result envelope every paid tool and `secondo_job_result` return.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One job's outcome, or its state while it still runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Envelope {
    /// False when the job failed, timed out, was cancelled or never started.
    pub ok: bool,
    /// The job, when one was created.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<JobInfo>,
    /// The verb's result: for ask, `answer` and `references`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Backend output that could not be parsed, returned as is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    /// Token counts the backend reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Things the caller should know that did not stop the job.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Set when `ok` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
    /// For a running job: the call that collects the result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<NextStep>,
}

impl Envelope {
    /// An error with no job, such as a refused or invalid call.
    pub fn error(error: ErrorInfo) -> Self {
        Envelope {
            ok: false,
            job: None,
            result: None,
            raw: None,
            usage: None,
            warnings: Vec::new(),
            error: Some(error),
            next_step: None,
        }
    }

    /// A job that is still running, with the call that collects it.
    pub fn running(job: JobInfo) -> Self {
        let next_step = NextStep::tool(
            "secondo_job_result",
            serde_json::json!({ "job_id": job.id }),
        );
        Envelope {
            ok: true,
            job: Some(job),
            result: None,
            raw: None,
            usage: None,
            warnings: Vec::new(),
            error: None,
            next_step: Some(next_step),
        }
    }
}

/// A job's identity and state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct JobInfo {
    /// Job ID, such as `j-1a2b3c4d`.
    pub id: String,
    /// The verb: `ask`, `review`, `challenge` or `delegate`.
    pub kind: String,
    /// The state.
    pub state: JobState,
    /// The backend that runs it.
    pub backend: String,
    /// The repository or directory it runs in.
    pub workspace: String,
    /// What was actually used.
    pub resolved: Resolved,
    /// The backend session, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionInfo>,
    /// The host session that started the job, when the host reports one on
    /// the tool call (Codex sends `_meta.sessionId`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_session: Option<String>,
    /// When the job was created, RFC 3339.
    pub created_at: String,
    /// How long it ran, once finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Job states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Created, process starting or running.
    Running,
    /// Finished and the result was read.
    Completed,
    /// Finished with an error, or its server went away.
    Failed,
    /// Stopped by the hard timeout or the inactivity watchdog.
    TimedOut,
    /// Stopped by `secondo_job_cancel` or server shutdown.
    Cancelled,
}

impl JobState {
    /// The name stored in the database and shown in results.
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Completed => "completed",
            JobState::Failed => "failed",
            JobState::TimedOut => "timed_out",
            JobState::Cancelled => "cancelled",
        }
    }

    /// Parse a stored name.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "running" => JobState::Running,
            "completed" => JobState::Completed,
            "failed" => JobState::Failed,
            "timed_out" => JobState::TimedOut,
            "cancelled" => JobState::Cancelled,
            _ => return None,
        })
    }

    /// Whether the job has finished.
    pub fn is_terminal(self) -> bool {
        self != JobState::Running
    }
}

/// What a job actually used. Values are passed through as given.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Resolved {
    /// The model, as requested or as the backend reported it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The effort, as requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The CLI profile, as requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The sandbox the job ran under.
    pub sandbox: String,
    /// The CLI version, when probed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli_version: Option<String>,
    /// `cross` when the backend is another provider than the host, `fresh`
    /// when it is the host's own in a new process; absent when the host is
    /// not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// Backends passed over before this one, and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<Skipped>,
}

/// A backend the choice passed over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Skipped {
    /// `claude` or `codex`.
    pub backend: String,
    /// Why: `not_installed`, `signed_out`, `not_allowed` or `mode`.
    pub reason: String,
}

/// The backend's own session, so it can be resumed by hand or later with
/// `continue_from`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionInfo {
    /// The backend's session or thread ID.
    pub provider_id: String,
    /// The command that resumes it in the CLI.
    pub resume: String,
}

/// Token counts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Usage {
    /// Input tokens, including cached ones.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// The input tokens read from the backend's prompt cache, when the CLI
    /// reports them. They cost a fraction of uncached input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    /// The cost in US dollars, when the CLI reports it (Claude Code does;
    /// for a subscription it is what the run would cost at API prices).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

/// An error with a code the caller can act on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ErrorInfo {
    /// The error code.
    pub code: ErrorCode,
    /// What happened, in one or two sentences.
    pub message: String,
    /// Whether the same call may succeed if tried again.
    pub retryable: bool,
    /// A call to try next, when one exists. Boxed to keep `Result`s that
    /// carry an `ErrorInfo` small.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<Box<NextStep>>,
}

impl ErrorInfo {
    /// An error with the code's default `retryable`.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        ErrorInfo {
            code,
            message: message.into(),
            retryable: code.retryable(),
            next_step: None,
        }
    }

    /// Attach a next step.
    pub fn next_step(mut self, step: NextStep) -> Self {
        self.next_step = Some(Box::new(step));
        self
    }
}

/// Error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The CLI is not on `PATH`.
    BackendMissing,
    /// The CLI is not signed in.
    BackendSignedOut,
    /// The CLI exited non-zero or reported an error.
    BackendFailed,
    /// The workspace does not exist or is not absolute.
    WorkspaceUnresolved,
    /// A git target outside a repository.
    NotARepository,
    /// The target has no changes.
    NothingToReview,
    /// `git worktree add` failed.
    WorktreeFailed,
    /// `continue_from` names a session the backend does not have, or a job
    /// with no resumable session.
    SessionNotFound,
    /// The hard timeout or the inactivity watchdog stopped the job.
    JobTimeout,
    /// The job was cancelled.
    JobCancelled,
    /// More jobs are running than `max_jobs`.
    ConcurrencyLimit,
    /// No job with that ID.
    JobNotFound,
    /// The job belongs to another session's server.
    JobNotOwned,
    /// A call made from inside a secondo job.
    RecursionRefused,
    /// An argument is invalid.
    InvalidArgument,
    /// Secondo's own setup is broken (state directory, config), so no call
    /// can succeed until it is fixed; `secondo doctor` names the problem.
    SetupError,
    /// Secondo itself failed: the state database, a file, a spawn.
    Internal,
}

impl ErrorCode {
    /// Whether a retry of the same call may succeed.
    pub fn retryable(self) -> bool {
        matches!(
            self,
            ErrorCode::JobTimeout | ErrorCode::ConcurrencyLimit | ErrorCode::Internal
        )
    }
}

/// A complete call the caller can make next.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NextStep {
    /// A tool to call, when the next step is a tool call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Its arguments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
    /// A shell command for the user, when the next step is outside MCP.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

impl NextStep {
    /// A tool call.
    pub fn tool(name: &str, arguments: Value) -> Self {
        NextStep {
            tool: Some(name.to_string()),
            arguments: Some(arguments),
            command: None,
        }
    }

    /// A command for the user to run.
    pub fn command(command: impl Into<String>) -> Self {
        NextStep {
            tool: None,
            arguments: None,
            command: Some(command.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_round_trip() {
        for s in [
            JobState::Running,
            JobState::Completed,
            JobState::Failed,
            JobState::TimedOut,
            JobState::Cancelled,
        ] {
            assert_eq!(JobState::parse(s.as_str()), Some(s));
            assert_eq!(serde_json::to_value(s).unwrap(), s.as_str());
        }
    }

    #[test]
    fn error_serializes_code_and_skips_empty_fields() {
        let e = Envelope::error(ErrorInfo::new(ErrorCode::ConcurrencyLimit, "busy"));
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"]["code"], "concurrency_limit");
        assert_eq!(v["error"]["retryable"], true);
        assert!(v.get("job").is_none());
        assert!(v.get("warnings").is_none());
    }
}
