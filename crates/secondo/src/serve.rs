//! `secondo serve`: the MCP server over stdio.

use crate::config::MAX_WAIT_SECONDS;
use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::config::Verb;
use crate::review::{ChallengeInput, ReviewInput};
use schemars::JsonSchema;
use secondo_backends::ask::{AskRequest, ask_job};
use secondo_backends::{BackendKind, Probe, ProbeConfig, executable, probe_all};
use secondo_core::{
    Envelope, ErrorCode, ErrorInfo, JobInfo, JobRequest, NextStep, Supervisor, SupervisorConfig,
    default_state_dir,
};
use serde::{Deserialize, Serialize};
use tower_mcp::extract::{Context, Json, RawArgs, State};
use tower_mcp::{CallToolResult, Content, McpRouter, StdioTransport, ToolBuilder};

const INSTRUCTIONS: &str = "\
secondo lets you ask a separate coding agent CLI (Claude Code or Codex) for a \
second opinion. The backend starts without this session's context, so the same \
provider as the host gives an independent view too. Call secondo_backends first: it is free and reports which \
backends are installed and signed in. secondo_ask answers a read-only \
question, secondo_review reviews git changes and returns findings, and \
secondo_challenge argues against a plan, files or changes. \
secondo_delegate has the backend make a change in a temporary git \
worktree and returns it as a branch and a diff, never applied to your tree. \
Each runs as a job; if it is still running when the call returns, collect it with \
secondo_job_result. A job's result, raw log and reviewed diff are also \
resources at secondo://jobs/{id}/result, /log, /diff and /commands, and each verb has \
a prompt of the same name. Findings are claims to check, not facts.";

pub(crate) const DEFAULT_WAIT_SECONDS: u64 = 120;
pub(crate) const DEFAULT_TIMEOUT_SECONDS: u64 = 1800;

/// Shared server state.
pub struct App {
    /// Where to find the backend CLIs.
    pub probe: ProbeConfig,
    /// The job supervisor, or why it could not start.
    pub supervisor: Result<Arc<Supervisor>, String>,
    /// `SECONDO_DEPTH` of this server's environment.
    pub depth: u32,
    /// This server's ancestor PIDs, read once at start.
    pub ancestors: Vec<u32>,
    /// Workspace when a call names none.
    pub default_workspace: PathBuf,
    /// The user config file, read on every call.
    pub user_config: Option<PathBuf>,
    /// Where `secondo_backends` looks for the state directory and plugins.
    pub setup_paths: crate::hosts::SetupPaths,
}

impl App {
    /// Build from the process environment.
    pub fn from_env() -> App {
        let user_config = crate::config::user_path();
        // A broken file is reported by every paid call, not here.
        let file = crate::config::load(user_config.as_deref(), None).unwrap_or_default();
        let supervisor = match default_state_dir() {
            Ok(dir) => {
                let mut config = SupervisorConfig::new(dir);
                (config.max_jobs, config.idle_timeout) = limits(&file);
                Supervisor::open(config)
            }
            Err(e) => Err(e),
        };
        App {
            probe: ProbeConfig::from_env(),
            supervisor,
            ancestors: secondo_core::ancestors(),
            depth: depth_of(std::env::var_os("SECONDO_DEPTH").as_deref()),
            default_workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            user_config,
            setup_paths: crate::hosts::SetupPaths::from_env(),
        }
    }

    /// The merged config for a call in `workspace`. Loading it also applies
    /// the user file's job limits, so changes need no restart.
    pub(crate) fn config(&self, workspace: &Path) -> Result<crate::config::Config, ErrorInfo> {
        let config = crate::config::load(self.user_config.as_deref(), Some(workspace))?;
        self.apply_job_limits(&config);
        Ok(config)
    }

    fn apply_job_limits(&self, config: &crate::config::Config) {
        if let Ok(sup) = &self.supervisor {
            let (max_jobs, idle) = limits(config);
            sup.set_limits(max_jobs, idle);
        }
    }

    pub(crate) fn supervisor(&self) -> Result<&Arc<Supervisor>, ErrorInfo> {
        self.supervisor.as_ref().map_err(|e| {
            ErrorInfo::new(ErrorCode::SetupError, e.clone())
                .next_step(NextStep::tool("secondo_backends", serde_json::json!({})))
        })
    }
}

/// `max_jobs` and the idle timeout from a config: the user file's values,
/// else the defaults; `SECONDO_MAX_JOBS` and `SECONDO_IDLE_TIMEOUT_SECONDS`
/// win over both.
fn limits(config: &crate::config::Config) -> (usize, Duration) {
    let env_u64 = |name: &str| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    let defaults = SupervisorConfig::new(PathBuf::new());
    let max_jobs = env_u64("SECONDO_MAX_JOBS")
        .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
        .or(config.max_jobs())
        .unwrap_or(defaults.max_jobs);
    let idle = env_u64("SECONDO_IDLE_TIMEOUT_SECONDS")
        .or(config.idle_timeout_seconds())
        .map(|s| Duration::from_secs(s.max(1)))
        .unwrap_or(defaults.idle_timeout);
    (max_jobs, idle)
}

/// Output of `secondo_backends`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BackendsOutput {
    /// One entry per backend secondo knows, installed or not.
    pub backends: Vec<Probe>,
    /// Config file, state directory and host plugin checks, as `secondo doctor` prints.
    pub setup: Setup,
    /// How a call that names no backend picks one, for the default
    /// workspace and this host.
    pub selection: Selection,
    /// When reviews start and how much the agent reports about findings.
    pub reviews: Reviews,
}

/// `[review] trigger`, `auto_min_lines` and `report`, and `[challenge]
/// report`, for the default workspace.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Reviews {
    /// `manual`, `auto` or `both`.
    pub trigger: String,
    /// The fewest changed lines an automatic review needs.
    pub auto_min_lines: u64,
    /// For a review: `silent`, `summary` or `discuss`.
    pub report: String,
    /// For a challenge: `silent`, `summary` or `discuss`.
    pub challenge_report: String,
}

impl Reviews {
    pub(crate) fn of(config: &crate::config::Config) -> Self {
        Reviews {
            trigger: config.trigger().name().into(),
            auto_min_lines: config.auto_min_lines(),
            report: config.report(Verb::Review).name().into(),
            challenge_report: config.report(Verb::Challenge).name().into(),
        }
    }
}

/// The layers of backend selection: installed and signed in are in
/// `backends`; this adds what config allows and what the default picks.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Selection {
    /// The top-level `backends` list, in order, when there is a list to report.
    pub allowed: Option<Vec<BackendKind>>,
    /// The file that sets `backends`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_by: Option<String>,
    /// A configured `default_backend` or per-tool backend that wins over
    /// the strategy, by tool (`ask`, `review`, `challenge`, `delegate`).
    pub configured: std::collections::BTreeMap<String, BackendKind>,
    /// A tool's own `backends` list, which wins over `allowed` for it, by
    /// tool.
    pub lists: std::collections::BTreeMap<String, Vec<BackendKind>>,
    /// Backend settings that a `backends` list makes secondo ignore, one
    /// sentence each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
    /// For a review: `list_order` (the `backends` order) or
    /// `cross_provider` (the provider that is not the host, then the
    /// host's own). `unavailable` means the configuration could not be loaded.
    pub strategy: String,
    /// What a review that names no backend, with none configured, would
    /// use.
    pub default: DefaultChoice,
}

/// The setup part of `secondo_backends`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Setup {
    /// The state directory, Claude Code plugin and Codex plugin sections.
    pub report: String,
    /// Its `problem:` and `next:` lines; empty when nothing needs doing.
    pub actions: Vec<String>,
}

/// Typed tool arguments. Unlike `Json<T>`, a call that sends no
/// `arguments` (JSON null) is read as an empty object, a null value for an
/// argument is read as the argument left out, and arguments that do not
/// deserialize become an `invalid_argument` error the handler returns as
/// an envelope, instead of a plain tool error.
/// The second field is the arguments as sent, with nulls dropped, for
/// [`complete_next_step`].
pub struct Args<T>(pub Result<T, ErrorInfo>, pub serde_json::Value);

/// Drop object members whose value is null, at every depth.
fn drop_nulls(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Null => serde_json::Value::Object(Default::default()),
        serde_json::Value::Object(map) => serde_json::Value::Object(drop_null_members(map)),
        other => other,
    }
}

fn drop_null_members(
    map: serde_json::Map<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    map.into_iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| match v {
            serde_json::Value::Object(m) => (k, serde_json::Value::Object(drop_null_members(m))),
            other => (k, other),
        })
        .collect()
}

impl<S, T: serde::de::DeserializeOwned> tower_mcp::extract::FromToolRequest<S> for Args<T> {
    type Rejection = tower_mcp::extract::JsonRejection;

    fn from_tool_request(
        _ctx: &tower_mcp::RequestContext,
        _state: &S,
        args: &serde_json::Value,
    ) -> Result<Self, Self::Rejection> {
        let raw = drop_nulls(args.clone());
        Ok(Args(
            serde_json::from_value(raw.clone()).map_err(|e| {
                ErrorInfo::new(
                    ErrorCode::InvalidArgument,
                    format!("invalid arguments: {e}"),
                )
            }),
            raw,
        ))
    }
}

impl<T: JsonSchema> tower_mcp::extract::HasSchema for Args<T> {
    fn schema() -> Option<serde_json::Value> {
        <Json<T> as tower_mcp::extract::HasSchema>::schema()
    }
}

/// The arguments, or return their error from the handler as an envelope.
macro_rules! take_args {
    ($args:expr) => {
        match $args {
            Ok(input) => input,
            Err(e) => return envelope_result(&Envelope::error(e), None),
        }
    };
}

/// Arguments a call sent that its tool does not have.
pub type Unknown = std::collections::BTreeMap<String, serde_json::Value>;

/// Refuse unknown arguments, named with `prefix` (such as `subject.`), and
/// add `hint` to the message.
pub(crate) fn refuse_unknown(unknown: &Unknown, prefix: &str, hint: &str) -> Result<(), ErrorInfo> {
    refuse_unknown_names(unknown_names(unknown, prefix), hint)
}

/// For a tool that takes `workspace`: a hint when an unknown argument is
/// another tool's name for the directory to work in.
pub(crate) fn workspace_hint(unknown: &Unknown) -> &'static str {
    let directory = unknown.keys().any(|k| {
        matches!(
            k.as_str(),
            "cwd" | "dir" | "directory" | "repo" | "repository" | "root" | "project"
        )
    });
    if directory {
        "; the directory to work in is `workspace`, an absolute path (default: the server's working directory)"
    } else {
        ""
    }
}

/// The names of unknown arguments, each with `prefix`.
pub(crate) fn unknown_names(unknown: &Unknown, prefix: &str) -> Vec<String> {
    unknown.keys().map(|k| format!("`{prefix}{k}`")).collect()
}

/// Refuse the named unknown arguments, if any, adding `hint`.
pub(crate) fn refuse_unknown_names(names: Vec<String>, hint: &str) -> Result<(), ErrorInfo> {
    if names.is_empty() {
        return Ok(());
    }
    let plural = if names.len() == 1 { "" } else { "s" };
    Err(ErrorInfo::new(
        ErrorCode::InvalidArgument,
        format!("unknown argument{plural} {}{hint}", names.join(", ")),
    ))
}

/// Arguments of `secondo_ask`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub struct AskInput {
    /// The question or request for a second opinion.
    pub question: String,
    /// `claude` or `codex`. Defaults to the first allowed backend that can
    /// run: the provider that is not the host, then the host's own, or the
    /// order of the `backends` setting.
    #[serde(default)]
    pub backend: Option<BackendKind>,
    /// `cross` (a provider other than the host's), `fresh` (the host's own
    /// provider in a new process) or `any` (the first allowed backend, the
    /// default).
    #[serde(default)]
    pub mode: Option<crate::serve::Mode>,
    /// Model, passed to the CLI as given.
    #[serde(default)]
    pub model: Option<String>,
    /// Effort, passed to the CLI as given.
    #[serde(default)]
    pub effort: Option<String>,
    /// Codex profile, passed as given.
    #[serde(default)]
    pub profile: Option<String>,
    /// Absolute path of the repository or directory to work in. Defaults to
    /// the server's working directory.
    #[serde(default)]
    pub workspace: Option<String>,
    /// Extra text added to the prompt, such as the relevant code or the
    /// options being weighed.
    #[serde(default)]
    pub context: Option<String>,
    /// Files packed into the prompt, relative to the workspace or absolute.
    /// Each is cut at 256 KiB and the total at 1 MiB; binary files and
    /// directories are skipped with a warning.
    #[serde(default)]
    pub context_paths: Option<Vec<String>>,
    /// A finished job whose result is added to the prompt, such as a review
    /// to discuss.
    #[serde(default)]
    pub from_job: Option<String>,
    /// Resume a backend session instead of starting fresh: a secondo job ID
    /// (j-...) or a backend session ID (which needs `backend`).
    #[serde(default)]
    pub continue_from: Option<String>,
    /// Extra CLI arguments, appended as given. Refused unless the user
    /// config sets `allow_extra_args = true`.
    #[serde(default)]
    pub extra_args: Option<Vec<String>>,
    /// `read_only` (default). Ask always runs read-only in your working
    /// tree; `inherit` is refused here.
    #[serde(default)]
    pub sandbox: Option<SandboxMode>,
    /// How long the call holds before returning a running job (0 to 600,
    /// default 120). A larger value is capped at 600.
    #[serde(default)]
    pub wait_seconds: Option<u64>,
    /// When `max_jobs` jobs are already running (on any server), wait up
    /// to this long for one to end before failing with `concurrency_limit`
    /// (0 to 600, default 0; a larger value is capped at 600).
    #[serde(default)]
    pub wait_for_slot_seconds: Option<u64>,
    /// Hard limit on the whole job (default 1800).
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    /// Arguments this tool does not have; refused before anything runs.
    #[serde(flatten)]
    #[schemars(skip)]
    pub unknown: Unknown,
}

/// Arguments of `secondo_job_status`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub struct JobStatusInput {
    /// One job. Omit to list recent jobs.
    #[serde(default)]
    pub job_id: Option<String>,
    /// When listing, only running jobs.
    #[serde(default)]
    pub running_only: bool,
    /// Arguments this tool does not have; refused before anything runs.
    #[serde(flatten)]
    #[schemars(skip)]
    pub unknown: Unknown,
}

/// One job in `secondo_job_status`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct JobStatus {
    /// The job.
    pub job: JobInfo,
    /// The latest progress message, while it runs in this server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
}

/// Output of `secondo_job_status`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct JobStatusOutput {
    /// The job asked for, or recent jobs, newest first.
    pub jobs: Vec<JobStatus>,
}

/// Arguments of `secondo_job_result`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub struct JobResultInput {
    /// The job.
    pub job_id: String,
    /// How long to wait for a running job (0 to 600, default 120). A
    /// larger value is capped at 600.
    #[serde(default)]
    pub wait_seconds: Option<u64>,
    /// Arguments this tool does not have; refused before anything runs.
    #[serde(flatten)]
    #[schemars(skip)]
    pub unknown: Unknown,
}

/// Arguments of `secondo_job_cancel`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub struct JobCancelInput {
    /// The job.
    pub job_id: String,
    /// Arguments this tool does not have; refused before anything runs.
    #[serde(flatten)]
    #[schemars(skip)]
    pub unknown: Unknown,
}

/// The MCP router with every tool secondo serves.
pub fn router(app: Arc<App>) -> McpRouter {
    let backends = {
        let app = Arc::clone(&app);
        ToolBuilder::new("secondo_backends")
            .title("List backends")
            .description(
                "Free. Lists the agent CLIs secondo can use (Claude Code, Codex): whether each \
                 is installed, its path and version, and its sign-in state. Also reports the \
                 config files, the state directory and the host plugins (Codex hook trust, tool \
                 timeout). Runs \
                 only each CLI's --version and status command, never a model. Call this first.",
            )
            .read_only_safe()
            .output_schema_for::<BackendsOutput>()
            // Takes no arguments. Read raw so a call that sends none (null)
            // works and one that sends any is refused.
            .input_schema(serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }))
            .extractor_handler(
                Arc::clone(&app),
                |State(app): State<Arc<App>>, ctx: Context, RawArgs(args): RawArgs| async move {
                    let unknown: Unknown = match args {
                        serde_json::Value::Object(map) => map.into_iter().collect(),
                        _ => Unknown::new(),
                    };
                    if let Err(e) = refuse_unknown(&unknown, "", "") {
                        return envelope_result(&Envelope::error(e), None);
                    }
                    let (report, _) = crate::hosts::render_setup(
                        &app.setup_paths,
                        &app.default_workspace,
                        app.user_config.as_deref(),
                    );
                    let host = ctx.client_info().map(|i| i.name);
                    let probes = probe_all(&app.probe).await;
                    record_sign_in(&probes);
                    let output = BackendsOutput {
                        backends: probes,
                        setup: Setup {
                            actions: crate::hosts::action_lines(&report),
                            report,
                        },
                        selection: selection(&app, host.as_deref()).await,
                        reviews: Reviews::of(
                            &app.config(&app.default_workspace).unwrap_or_default(),
                        ),
                    };
                    CallToolResult::from_serialize(&output)
                },
            )
            .build()
    };

    let ask = ToolBuilder::new("secondo_ask")
        .title("Ask another agent")
        .description(
            "Paid: runs a model. Asks Claude Code or Codex a read-only question in the \
             workspace and returns its answer. The backend can read files but not change \
             them. Holds up to wait_seconds; if the job is still running, returns it with \
             a secondo_job_result call to collect it.",
        )
        .read_only()
        .output_schema_for::<Envelope>()
        .extractor_handler(
            Arc::clone(&app),
            |State(app): State<Arc<App>>, ctx: Context, Args(args, sent): Args<AskInput>| async move {
                let input = take_args!(args);
                let envelope = ask(&app, &ctx, input).await;
                envelope_result(&complete_next_step(envelope, "secondo_ask", &sent), None)
            },
        )
        .build();

    let review = ToolBuilder::new("secondo_review")
        .title("Review changes")
        .description(
            "Paid: runs a model. Has Claude Code or Codex review git changes: uncommitted \
             work with untracked files (default), staged changes, the branch against a base, \
             or one commit. The backend reads a snapshot in a temporary worktree, so edits made \
             meanwhile do not change what is reviewed. Returns a verdict and findings with \
             severity, file and lines, input coverage, and reviewer-reported coverage gaps. \
             Input coverage records files in the diff, skips and truncation. Holds up to wait_seconds like secondo_ask.",
        )
        .read_only()
        .output_schema_for::<Envelope>()
        .extractor_handler(
            Arc::clone(&app),
            |State(app): State<Arc<App>>, ctx: Context, Args(args, sent): Args<ReviewInput>| async move {
                let input = take_args!(args);
                let envelope = crate::review::review(&app, &ctx, input).await;
                envelope_result(&complete_next_step(envelope, "secondo_review", &sent), None)
            },
        )
        .build();

    let delegate = ToolBuilder::new("secondo_delegate")
        .title("Delegate a task")
        .description(
            "Paid: runs a model. Has Claude Code or Codex do a task in a temporary git \
             worktree that starts from HEAD plus your uncommitted changes (or from `base`). \
             Writes are limited to that worktree. The result is a commit, kept by the ref \
             refs/secondo/jobs/<job-id>/<nonce> (no branch is made), and returned with the \
             changed files, the diff stat, the diff as a resource and the commands to take \
             it. Nothing is applied to your working tree. Holds up to wait_seconds like secondo_ask.",
        )
        .output_schema_for::<Envelope>()
        .extractor_handler(
            Arc::clone(&app),
            |State(app): State<Arc<App>>,
             ctx: Context,
             Args(args, sent): Args<crate::delegate::DelegateInput>| async move {
                let input = take_args!(args);
                let envelope = crate::delegate::delegate(&app, &ctx, input).await;
                envelope_result(
                    &complete_next_step(envelope, "secondo_delegate", &sent),
                    app.supervisor.as_deref().ok(),
                )
            },
        )
        .build();

    let challenge =
        ToolBuilder::new("secondo_challenge")
            .title("Challenge a plan or change")
            .description(
                "Paid: runs a model. Has Claude Code or Codex argue against a subject: a plan or \
             decision as text, files, or git changes as in secondo_review. Returns a verdict \
             (approve, needs_attention, block), findings, and the assumptions it tested. \
             Read-only. Holds up to wait_seconds like secondo_ask.",
            )
            .read_only()
            .output_schema_for::<Envelope>()
            .extractor_handler(
                Arc::clone(&app),
                |State(app): State<Arc<App>>,
                 ctx: Context,
                 Args(args, sent): Args<ChallengeInput>| async move {
                    let input = take_args!(args);
                    let envelope = crate::review::challenge(&app, &ctx, input).await;
                    envelope_result(
                        &complete_next_step(envelope, "secondo_challenge", &sent),
                        None,
                    )
                },
            )
            .build();

    let job_status = ToolBuilder::new("secondo_job_status")
        .title("Job status")
        .description("Free. One job's state and progress, or recent jobs, newest first.")
        .read_only_safe()
        .output_schema_for::<JobStatusOutput>()
        .extractor_handler(
            Arc::clone(&app),
            |State(app): State<Arc<App>>, Args(args, _): Args<JobStatusInput>| async move {
                let input = take_args!(args);
                match job_status(&app, input) {
                    Ok(output) => CallToolResult::from_serialize(&output),
                    Err(e) => envelope_result(&Envelope::error(e), None),
                }
            },
        )
        .build();

    let job_result = ToolBuilder::new("secondo_job_result")
        .title("Job result")
        .description(
            "Free. A job's result envelope, waiting up to wait_seconds while it runs.",
        )
        .read_only_safe()
        .output_schema_for::<Envelope>()
        .extractor_handler(
            Arc::clone(&app),
            |State(app): State<Arc<App>>, ctx: Context, Args(args, _): Args<JobResultInput>| async move {
                let input = take_args!(args);
                if let Err(e) = refuse_unknown(&input.unknown, "", "") {
                    return envelope_result(&Envelope::error(e), None);
                }
                let envelope = match app.supervisor() {
                    Ok(sup) => {
                        let wait = wait_duration(input.wait_seconds);
                        match sup.wait(&input.job_id, wait, progress_reporter(&ctx)).await {
                            Ok(envelope) => sup.with_current_take(envelope).await,
                            Err(e) => Envelope::error(e),
                        }
                    }
                    Err(e) => Envelope::error(e),
                };
                envelope_result(&envelope, app.supervisor.as_deref().ok())
            },
        )
        .build();

    let job_cancel = ToolBuilder::new("secondo_job_cancel")
        .title("Cancel job")
        .description(
            "Free. Cancels a running job and kills its process tree. Returns the job's current result.",
        )
        .destructive()
        .idempotent()
        .output_schema_for::<Envelope>()
        .extractor_handler(
            Arc::clone(&app),
            |State(app): State<Arc<App>>, Args(args, _): Args<JobCancelInput>| async move {
                let input = take_args!(args);
                if let Err(e) = refuse_unknown(&input.unknown, "", "") {
                    return envelope_result(&Envelope::error(e), None);
                }
                let mut envelope = match app.supervisor() {
                    Ok(sup) => match sup.cancel(&input.job_id).await {
                        Ok(envelope) => sup.with_current_take(envelope).await,
                        Err(e) => Envelope::error(e),
                    },
                    Err(e) => Envelope::error(e),
                };
                // The cancel worked: that is not a failed call.
                if envelope
                    .error
                    .as_ref()
                    .is_some_and(|e| e.code == ErrorCode::JobCancelled)
                {
                    envelope.ok = true;
                    envelope.error = None;
                }
                envelope_result(&envelope, app.supervisor.as_deref().ok())
            },
        )
        .build();

    let config_tool =
        ToolBuilder::new("secondo_config")
            .title("Show or change config")
            .description(
                "Free, never starts a model. Shows secondo's config files (user and repository), \
             each setting they set with the file it comes from, and any problems. With `set` \
             it changes one setting in one file, keeping the file's comments, and refuses a \
             change that would make the file invalid. Changes apply to the next call; no \
             restart. Use it when the user asks to change how secondo behaves, for example \
             `{\"set\": {\"key\": \"hooks.stop_review\", \"value\": true}}`. It does not set \
             `allow_extra_args` or `allow_full_access`: the user adds those to the user file \
             by hand.",
            )
            .idempotent()
            .output_schema_for::<crate::config_tool::ConfigOutput>()
            .extractor_handler(
                Arc::clone(&app),
                |State(app): State<Arc<App>>,
                 Args(args, _): Args<crate::config_tool::ConfigInput>| async move {
                    let input = take_args!(args);
                    // A server inside a job reads config but never changes it:
                    // a backend could otherwise turn on allow_full_access.
                    let workspace =
                        refuse_unknown(&input.unknown, "", workspace_hint(&input.unknown))
                            .and_then(|()| match input.set {
                                Some(_) => refuse_inside_job_to(&app, "change config"),
                                None => Ok(()),
                            })
                            .and_then(|()| {
                                resolve_workspace(
                                    input.workspace.as_deref(),
                                    &app.default_workspace,
                                )
                            });
                    let output = match workspace {
                        Ok(ws) => crate::config_tool::run_locked(
                            app.user_config.as_deref(),
                            &ws,
                            input.set.as_ref(),
                            app.setup_paths.state_dir.as_deref().ok(),
                        ),
                        Err(e) => crate::config_tool::ConfigOutput {
                            ok: false,
                            error: Some(e),
                            files: Vec::new(),
                            settings: Vec::new(),
                            changed: None,
                            user_only_keys: Vec::new(),
                            ignored: Vec::new(),
                        },
                    };
                    // Apply the user limits now, independently of repository config.
                    if output.changed.is_some()
                        && let Ok(user) = crate::config::load(app.user_config.as_deref(), None)
                    {
                        app.apply_job_limits(&user);
                    }
                    let mut result = CallToolResult::from_serialize(&output)?;
                    result.is_error = !output.ok;
                    Ok(result)
                },
            )
            .build();

    let dismiss = ToolBuilder::new("secondo_dismiss")
        .title("Dismiss findings")
        .description(
            "Free, never starts a model. Marks findings from a finished review or challenge as \
             known or not relevant, so later reviews and challenges of the same repository \
             move a matching finding (same file and lines, or same title) to `dismissed` \
             instead of `findings`. Record a dismissal only for \
             findings you checked and found wrong for this repository (already known or \
             accepted, or not a problem in this code), with a one-sentence `note`. A \
             dismissal hides the finding from every later review and challenge of the \
             repository, so do not dismiss a correct finding because it is outside the \
             question you asked. `undo: true` removes a dismissal, such as one made by \
             mistake.",
        )
        .idempotent()
        .output_schema_for::<crate::dismiss::DismissOutput>()
        .extractor_handler(
            Arc::clone(&app),
            |State(app): State<Arc<App>>, Args(args, _): Args<crate::dismiss::DismissInput>| async move {
                let input = take_args!(args);
                let output = crate::dismiss::run(&app, input);
                let mut result = CallToolResult::from_serialize(&output)?;
                result.is_error = !output.ok;
                Ok(result)
            },
        )
        .build();

    let mut router = McpRouter::new()
        .server_info("secondo", env!("CARGO_PKG_VERSION"))
        .instructions(INSTRUCTIONS)
        .tool(backends)
        .tool(config_tool)
        .tool(ask)
        .tool(review)
        .tool(challenge)
        .tool(delegate)
        .tool(job_status)
        .tool(job_result)
        .tool(job_cancel)
        .tool(dismiss);
    for template in crate::resources::templates(&app) {
        router = router.resource_template(template);
    }
    // Job resources are read on demand: there is no update stream to
    // subscribe to and the template list never changes.
    router = router
        .resource_subscriptions(false)
        .resources_list_changed(false);
    for prompt in crate::resources::prompts() {
        router = router.prompt(prompt);
    }
    router
}

/// Serve over stdio until the client closes stdin, then cancel every job.
pub async fn run() -> Result<(), tower_mcp::BoxError> {
    let app = Arc::new(App::from_env());
    if let Ok(sup) = &app.supervisor {
        sup.spawn_heartbeat();
        // Leftover worktrees and expired delegate branches, off the request
        // path. Only the user file decides the branch TTL, and a user file
        // that does not load prunes no branches.
        let ttl = crate::config::load(app.user_config.as_deref(), None)
            .ok()
            .and_then(|c| c.branch_ttl());
        let sup = Arc::clone(sup);
        tokio::task::spawn_blocking(move || {
            sup.cleanup_collecting(
                ttl,
                secondo_core::supervisor::FINISHED_WORKTREE_GRACE,
                &|record, job_dir, worktree| {
                    crate::delegate::collect_orphan(&sup, record, job_dir, worktree)
                },
            )
        });
    }
    let mut transport = StdioTransport::new(router(Arc::clone(&app)));
    // Once stdin closes the client is gone: a call still waiting for a job
    // slot must not start one, and the transport waits for it to return.
    if let Ok(sup) = &app.supervisor {
        let handle = transport.handle();
        let sup = Arc::clone(sup);
        tokio::spawn(async move {
            handle.stopping().await;
            sup.close_admission();
        });
    }
    let transport = transport.run();
    let result = tokio::select! {
        r = transport => Some(r),
        () = shutdown_signal() => None,
    };
    if let Ok(sup) = &app.supervisor {
        sup.shutdown().await;
    }
    match result {
        Some(r) => r?,
        // The stdin reader may still be blocked in a read that never ends;
        // the jobs are gone, so leave now.
        None => std::process::exit(0),
    }
    Ok(())
}

/// SIGTERM, SIGINT or SIGHUP; Ctrl-C or console close on Windows.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut int), Ok(mut hup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
            signal(SignalKind::hangup()),
        ) else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
            _ = hup.recv() => {}
        }
    }
    #[cfg(windows)]
    {
        let (Ok(mut c), Ok(mut close)) = (
            tokio::signal::windows::ctrl_c(),
            tokio::signal::windows::ctrl_close(),
        ) else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = c.recv() => {}
            _ = close.recv() => {}
        }
    }
    #[cfg(not(any(unix, windows)))]
    std::future::pending::<()>().await
}

async fn ask(app: &App, ctx: &Context, input: AskInput) -> Envelope {
    match start_ask(app, ctx, input).await {
        Ok(envelope) => envelope,
        Err(e) => Envelope::error(e),
    }
}

/// The nesting depth from `SECONDO_DEPTH`, for the server and the hook.
/// Unset or empty is 0; any value that is not a non-negative number
/// (whitespace, a sign, text, bytes that are not UTF-8) counts as nested
/// (1), so a mangled value never turns the recursion guard off.
pub(crate) fn depth_of(value: Option<&std::ffi::OsStr>) -> u32 {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return 0;
    };
    value
        .to_str()
        .filter(|v| v.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// Jobs never start from a server that itself runs inside a job.
pub(crate) fn refuse_inside_job(app: &App) -> Result<(), ErrorInfo> {
    refuse_inside_job_to(app, "start jobs")
}

/// Refuse `action` when this server runs inside a job.
pub(crate) fn refuse_inside_job_to(app: &App, action: &str) -> Result<(), ErrorInfo> {
    if app.depth >= 1 {
        return Err(ErrorInfo::new(
            ErrorCode::RecursionRefused,
            format!(
                "this secondo server runs inside a secondo job (SECONDO_DEPTH is set), so it does not {action}"
            ),
        ));
    }
    // A backend CLI may drop SECONDO_DEPTH from its children's environment;
    // the process tree still shows where this server runs.
    if let Ok(sup) = app.supervisor()
        && let Some(job) = sup.running_job_among(&app.ancestors)
    {
        return Err(ErrorInfo::new(
            ErrorCode::RecursionRefused,
            format!(
                "this secondo server runs inside secondo job {job} (its backend is an ancestor process), so it does not {action}"
            ),
        ));
    }
    Ok(())
}

async fn start_ask(app: &App, ctx: &Context, input: AskInput) -> Result<Envelope, ErrorInfo> {
    refuse_unknown(&input.unknown, "", workspace_hint(&input.unknown))?;
    refuse_inside_job(app)?;
    if input.question.trim().is_empty() {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`question` is empty",
        ));
    }
    let sup = app.supervisor()?;
    let resume = input
        .continue_from
        .as_deref()
        .map(|c| crate::context::resolve_continue(sup, c, input.backend, "secondo_ask"))
        .transpose()?;
    let requested_workspace = input.workspace.clone().or_else(|| {
        resume
            .as_ref()
            .and_then(|r| r.workspace.as_ref())
            .map(|w| w.display().to_string())
    });
    let workspace = resolve_workspace(requested_workspace.as_deref(), &app.default_workspace)?;
    let config = app.config(&workspace)?;
    let extra_args = check_extra_args(&config, input.extra_args)?;
    let inherit_sandbox = check_sandbox(&config, input.sandbox, false)?;
    let host = ctx.client_info().map(|i| i.name);
    let chosen = choose_backend(
        requested(
            resume.as_ref().map(|r| r.backend),
            input.backend,
            config.backend(Verb::Ask),
        ),
        input.mode.unwrap_or_default(),
        Verb::Ask,
        host.as_deref(),
        &app.probe,
        &config,
    )
    .await?;
    let (backend, program) = (chosen.kind, chosen.path.clone());
    let defaults = config.backend_defaults(Verb::Ask, backend);
    let packed = crate::context::pack(
        sup,
        &workspace,
        input.context_paths.as_deref(),
        input.from_job.as_deref(),
    )
    .await?;

    let job = ask_job(AskRequest {
        git_reads: None,
        protect: Vec::new(),
        write_root: None,
        tmp_dir: None,
        backend,
        program,
        workspace: workspace.clone(),
        prompt: ask_prompt(
            &input.question,
            packed.with_context(input.context.as_deref()).as_deref(),
        ),
        resume: resume.map(|r| r.session),
        warnings: packed.warnings,
        model: input.model.or(defaults.model),
        effort: input.effort.or(defaults.effort),
        profile: input.profile.or(defaults.profile),
        codex_home: app.probe.codex_home.clone(),
        cli_version: None,
        structured: None,
        persist_session: true,
        extra_args,
        inherit_sandbox,
        write: Default::default(),
    });
    let timeout = Duration::from_secs(
        input
            .timeout_seconds
            .or(config.timeout_seconds(Verb::Ask))
            .unwrap_or(DEFAULT_TIMEOUT_SECONDS)
            .max(1),
    );
    let info = sup
        .start_waiting(
            JobRequest {
                id: None,
                on_finish: None,
                host_session: host_session(ctx),
                after_run: None,
                kind: "ask".to_string(),
                backend: backend.program().to_string(),
                workspace,
                resolved: {
                    let mut resolved = job.resolved;
                    chosen.record(&mut resolved);
                    resolved
                },
                spec: job.spec,
                timeout,
                parser: job.parser,
            },
            slot_wait(input.wait_for_slot_seconds),
            &|| !ctx.is_cancelled(),
        )
        .await?;
    sup.wait(
        &info.id,
        wait_duration(input.wait_seconds.or(config.wait_seconds(Verb::Ask))),
        progress_reporter(ctx),
    )
    .await
}

/// The `sandbox` argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    /// Read-only (the default for ask, review and challenge).
    ReadOnly,
    /// The CLI's own config decides. Only for jobs that run outside your
    /// working tree: review, challenge of git changes, and delegate (in its
    /// temporary worktree).
    Inherit,
    /// Writes in the workspace: for `secondo_delegate`, not these verbs.
    WorkspaceWrite,
    /// No sandbox: for `secondo_delegate`, and only with
    /// `allow_full_access = true` in the user config.
    Full,
}

/// Whether a job inherits the CLI's sandbox, or why the requested sandbox
/// is refused. `in_snapshot` is true when the backend runs in a temporary
/// worktree rather than the caller's tree.
pub(crate) fn check_sandbox(
    config: &crate::config::Config,
    requested: Option<SandboxMode>,
    in_snapshot: bool,
) -> Result<bool, ErrorInfo> {
    let refuse = |m: String| Err(ErrorInfo::new(ErrorCode::InvalidArgument, m));
    match requested.unwrap_or(SandboxMode::ReadOnly) {
        SandboxMode::ReadOnly => Ok(false),
        SandboxMode::Inherit if in_snapshot => Ok(true),
        SandboxMode::Inherit => refuse(
            "sandbox `inherit` is accepted only where the backend runs in a temporary snapshot \
             (secondo_review, or secondo_challenge of git changes); this job would run in your \
             working tree, so it stays read_only"
                .to_string(),
        ),
        SandboxMode::Full if !config.allow_full_access() => refuse(
            "sandbox `full` is only for secondo_delegate; ask, review and challenge are \
             read-only. For secondo_delegate it also needs `allow_full_access = true` in the \
             user config file, which only the user sets"
                .to_string(),
        ),
        SandboxMode::WorkspaceWrite | SandboxMode::Full => refuse(
            "ask, review and challenge are read-only; write sandboxes are for secondo_delegate"
                .to_string(),
        ),
    }
}

/// `extra_args` pass only when the user config allows them.
pub(crate) fn check_extra_args(
    config: &crate::config::Config,
    extra_args: Option<Vec<String>>,
) -> Result<Vec<String>, ErrorInfo> {
    let args = extra_args.unwrap_or_default();
    if !args.is_empty() && !config.allow_extra_args() {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`extra_args` is off, and only the user turns it on: ask the user to set \
             `allow_extra_args = true` at the top level of the user config file. secondo_config \
             does not set it",
        ));
    }
    Ok(args)
}

/// The host session ID the client sent with the tool call, if any. Codex
/// sends `sessionId` in `_meta`; Claude Code sends none.
pub(crate) fn host_session(ctx: &Context) -> Option<String> {
    let meta = ctx.request_meta()?;
    let id = meta
        .get("sessionId")
        .or_else(|| meta.get("x-codex-turn-metadata")?.get("session_id"))?
        .as_str()?;
    (!id.is_empty() && id.len() <= 200).then(|| id.to_string())
}

pub(crate) fn progress_reporter(ctx: &Context) -> impl FnMut(String) + '_ {
    let mut step = 0.0;
    move |message: String| {
        step += 1.0;
        ctx.report_progress_sync(step, None, Some(&message));
    }
}

/// How long a paid call waits for a job slot: `wait_for_slot_seconds`, at
/// most 600, default 0.
pub(crate) fn slot_wait(seconds: Option<u64>) -> Duration {
    Duration::from_secs(seconds.unwrap_or(0).min(MAX_WAIT_SECONDS))
}

pub(crate) fn wait_duration(seconds: Option<u64>) -> Duration {
    Duration::from_secs(
        seconds
            .unwrap_or(DEFAULT_WAIT_SECONDS)
            .min(MAX_WAIT_SECONDS),
    )
}

pub(crate) fn resolve_workspace(
    requested: Option<&str>,
    default: &Path,
) -> Result<PathBuf, ErrorInfo> {
    let path = match requested {
        Some(p) => {
            let path = PathBuf::from(p);
            if !path.is_absolute() {
                return Err(ErrorInfo::new(
                    ErrorCode::WorkspaceUnresolved,
                    format!("workspace must be an absolute path, got {p}"),
                ));
            }
            path
        }
        None => default.to_path_buf(),
    };
    if path.is_dir() {
        Ok(path)
    } else {
        Err(ErrorInfo::new(
            ErrorCode::WorkspaceUnresolved,
            format!("workspace {} is not a directory", path.display()),
        ))
    }
}

/// The selection layers for the default workspace. A config that does not
/// load counts as empty; paid calls report its error.
pub(crate) async fn selection(app: &App, host: Option<&str>) -> Selection {
    match app.config(&app.default_workspace) {
        Ok(config) => selection_for(&config, &app.probe, host).await,
        Err(error) => Selection {
            allowed: None,
            allowed_by: None,
            configured: Default::default(),
            lists: Default::default(),
            ignored: Vec::new(),
            strategy: "unavailable".into(),
            default: DefaultChoice {
                backend: None,
                reason: error.message,
            },
        },
    }
}

/// The selection layers for one config.
pub(crate) async fn selection_for(
    config: &crate::config::Config,
    probe: &ProbeConfig,
    host: Option<&str>,
) -> Selection {
    let configured = [
        ("ask", Verb::Ask),
        ("review", Verb::Review),
        ("challenge", Verb::Challenge),
        ("delegate", Verb::Delegate),
    ]
    .into_iter()
    .filter_map(|(name, verb)| config.backend(verb).map(|b| (name.to_string(), b)))
    .collect();
    let lists = [Verb::Ask, Verb::Review, Verb::Challenge, Verb::Delegate]
        .into_iter()
        .filter_map(|verb| {
            let own = config.backends_for(verb);
            (own != config.backends()).then(|| own.map(|l| (verb.name().to_string(), l)))?
        })
        .collect();
    let default = match default_choice(host, probe, config, Verb::Review, Mode::Any).await {
        Ok((d, _)) | Err((d, _)) => d,
    };
    Selection {
        allowed: config.backends(),
        allowed_by: config.backends().map(|_| config.backends_source()),
        configured,
        lists,
        ignored: config.ignored_backends(),
        strategy: if config.backends_for(Verb::Review).is_some() {
            "list_order".into()
        } else {
            "cross_provider".into()
        },
        default,
    }
}

/// The backend a call with no backend would use, and why.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct DefaultChoice {
    /// `None` when a backend could not be selected.
    pub backend: Option<BackendKind>,
    /// Why, in a sentence.
    pub reason: String,
}

/// How long a sign-in check is reused.
const SIGN_IN_TTL: Duration = Duration::from_secs(120);

type SignInCache = std::collections::HashMap<PathBuf, (std::time::Instant, bool)>;
static SIGN_IN: std::sync::Mutex<Option<SignInCache>> = std::sync::Mutex::new(None);

/// Record what probes found, so the next choice uses the sign-in state a
/// report just showed.
pub(crate) fn record_sign_in(probes: &[Probe]) {
    if let Ok(mut c) = SIGN_IN.lock() {
        let map = c.get_or_insert_with(Default::default);
        for p in probes {
            if let Some(path) = &p.path {
                map.insert(
                    PathBuf::from(path),
                    (
                        std::time::Instant::now(),
                        p.auth.state == secondo_backends::AuthState::SignedOut,
                    ),
                );
            }
        }
    }
}

/// Whether the backend at `path` reports that it is signed out. A check
/// that cannot tell counts as signed in: the job then reports the real
/// error. Results are reused for [`SIGN_IN_TTL`].
async fn signed_out(kind: BackendKind, path: &Path, probe: &ProbeConfig) -> bool {
    if let Some((at, out)) = SIGN_IN
        .lock()
        .ok()
        .and_then(|c| c.as_ref().and_then(|m| m.get(path).copied()))
        && at.elapsed() < SIGN_IN_TTL
    {
        return out;
    }
    let probed = secondo_backends::probe(kind, probe).await;
    let out = probed.auth.state == secondo_backends::AuthState::SignedOut;
    if let Ok(mut c) = SIGN_IN.lock() {
        c.get_or_insert_with(Default::default)
            .insert(path.to_path_buf(), (std::time::Instant::now(), out));
    }
    out
}

/// The per-call `mode`: which kind of second opinion to get.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// A provider other than the host's: a different model.
    Cross,
    /// The host's own provider in a new process: the same model with a
    /// fresh context.
    Fresh,
    /// The first candidate in order (the default).
    #[default]
    Any,
}

/// The provider the host is, from its client name.
pub(crate) fn host_provider(host: Option<&str>) -> Option<BackendKind> {
    let host = host?.to_ascii_lowercase();
    if host.contains("codex") {
        Some(BackendKind::Codex)
    } else if host.contains("claude") {
        Some(BackendKind::Claude)
    } else {
        None
    }
}

/// `cross` or `fresh` for a backend under this host; `None` when the host
/// is not known.
pub(crate) fn relation(host: Option<&str>, kind: BackendKind) -> Option<&'static str> {
    host_provider(host).map(|h| if h == kind { "fresh" } else { "cross" })
}

pub(crate) fn fits(mode: Mode, host: Option<&str>, kind: BackendKind) -> bool {
    match mode {
        Mode::Any => true,
        Mode::Cross => relation(host, kind) == Some("cross"),
        Mode::Fresh => relation(host, kind) == Some("fresh"),
    }
}

/// A chosen backend, with what was passed over.
#[derive(Debug, Clone)]
pub(crate) struct Chosen {
    pub kind: BackendKind,
    pub path: PathBuf,
    pub mode: Option<&'static str>,
    pub skipped: Vec<secondo_core::Skipped>,
}

impl Chosen {
    /// Record the mode and the skipped backends in a job's `resolved`.
    pub(crate) fn record(&self, resolved: &mut secondo_core::Resolved) {
        resolved.mode = self.mode.map(str::to_string);
        resolved.skipped = self.skipped.clone();
    }
}

const ALL: [BackendKind; 2] = [BackendKind::Claude, BackendKind::Codex];

/// The order a call with no backend tries: the verb's `backends` list as
/// written, else the provider that is not the host, then the host's own.
fn default_order(
    host: Option<&str>,
    config: &crate::config::Config,
    verb: Verb,
) -> Vec<BackendKind> {
    if let Some(list) = config.backends_for(verb) {
        let mut seen = Vec::new();
        for k in list {
            if !seen.contains(&k) {
                seen.push(k);
            }
        }
        return seen;
    }
    match host_provider(host) {
        Some(BackendKind::Codex) => vec![BackendKind::Claude, BackendKind::Codex],
        _ => vec![BackendKind::Codex, BackendKind::Claude],
    }
}

fn skip(kind: BackendKind, reason: &str) -> secondo_core::Skipped {
    secondo_core::Skipped {
        backend: kind.program().to_string(),
        reason: reason.to_string(),
    }
}

fn mode_unknown_host() -> ErrorInfo {
    ErrorInfo::new(
        ErrorCode::InvalidArgument,
        "`mode` cross or fresh requires a client with a known provider. Omit `mode`. \
         You can name a provider with `backend`.",
    )
}

/// The backend a call with no backend and no configured one would use,
/// with why, the path, the skipped backends, and the error when none fits.
pub(crate) async fn default_choice(
    host: Option<&str>,
    probe: &ProbeConfig,
    config: &crate::config::Config,
    verb: Verb,
    mode: Mode,
) -> Result<(DefaultChoice, Chosen), (DefaultChoice, ErrorInfo)> {
    let none = |reason: String, err: ErrorInfo| {
        Err((
            DefaultChoice {
                backend: None,
                reason,
            },
            err,
        ))
    };
    if mode != Mode::Any && host_provider(host).is_none() {
        return none(
            "none: the host's provider is not known".into(),
            mode_unknown_host(),
        );
    }
    let order = default_order(host, config, verb);
    let mut skipped: Vec<secondo_core::Skipped> = ALL
        .iter()
        .filter(|k| !order.contains(k))
        .map(|k| skip(*k, "not_allowed"))
        .collect();
    // Name the list that decided: the verb's own or the top-level one,
    // with its file.
    // Neutral wording: it explains a choice, a fallback and a failure.
    let pinned = config.backends_for(verb).map(|b| {
        let mut names: Vec<_> = Vec::new();
        for name in b.iter().map(|k| k.program()) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let source = config.backends_source_for(verb);
        if let [only] = names.as_slice() {
            format!("{source} allows only {only}")
        } else {
            format!("{source} allows {}, in that order", names.join(", "))
        }
    });
    let mut missing = None;
    let mut fallback: Option<(BackendKind, PathBuf)> = None;
    let mut notes = Vec::new();
    for kind in order.iter().copied() {
        if !fits(mode, host, kind) {
            skipped.push(skip(kind, "mode"));
            continue;
        }
        match executable(kind, probe) {
            Ok(path) => {
                if signed_out(kind, &path, probe).await {
                    skipped.push(skip(kind, "signed_out"));
                    notes.push(format!("{} is signed out", kind.program()));
                    fallback.get_or_insert((kind, path));
                    continue;
                }
                let mut why = Vec::new();
                if let Some(p) = &pinned {
                    why.push(p.clone());
                } else if relation(host, kind) == Some("cross") {
                    why.push("it is the provider that is not the host".into());
                } else if relation(host, kind) == Some("fresh") {
                    why.push("the host's own provider, in a fresh context".into());
                } else {
                    why.push(
                        "the client provider is unknown, so Secondo tries Codex before Claude Code"
                            .into(),
                    );
                }
                if mode != Mode::Any {
                    why.push(format!(
                        "mode {}",
                        if mode == Mode::Cross {
                            "cross"
                        } else {
                            "fresh"
                        }
                    ));
                }
                why.extend(notes);
                why.extend(
                    skipped
                        .iter()
                        .filter(|s| s.reason == "not_installed")
                        .map(|s| format!("{} is not installed", s.backend)),
                );
                let reason = format!("{}: {}", kind.program(), why.join("; "));
                return Ok((
                    DefaultChoice {
                        backend: Some(kind),
                        reason,
                    },
                    Chosen {
                        kind,
                        path,
                        mode: relation(host, kind),
                        skipped,
                    },
                ));
            }
            Err(m) => {
                skipped.push(skip(kind, "not_installed"));
                missing = Some(
                    ErrorInfo::new(ErrorCode::BackendMissing, m)
                        .next_step(NextStep::tool("secondo_backends", serde_json::json!({})))
                        .with_backend(kind),
                );
            }
        }
    }
    // A signed-out backend runs only when nothing usable is left at all: a
    // usable backend that `mode` excluded means the mode is the problem.
    if fallback.is_some() && mode != Mode::Any {
        for s in skipped.iter().filter(|s| s.reason == "mode") {
            let Some(kind) = ALL.iter().copied().find(|k| k.program() == s.backend) else {
                continue;
            };
            if let Ok(path) = executable(kind, probe)
                && !signed_out(kind, &path, probe).await
            {
                let which = if mode == Mode::Cross {
                    "cross"
                } else {
                    "fresh"
                };
                return none(
                    format!("none: the {which} backend is signed out"),
                    ErrorInfo::new(
                        ErrorCode::InvalidArgument,
                        format!(
                            "`mode` {which}: {} is signed out, and {} can run but is not {which}; sign in, or change `mode`",
                            fallback
                                .as_ref()
                                .map_or("the backend", |(k, _)| k.program()),
                            kind.program()
                        ),
                    ),
                );
            }
        }
    }
    if let Some((kind, path)) = fallback {
        let mut reason = format!(
            "{}: every allowed backend that is installed is signed out",
            kind.program()
        );
        if let Some(p) = &pinned {
            reason.push_str(&format!(" ({p})"));
        }
        // The fallback was recorded as skipped; it runs after all.
        skipped.retain(|s| s.backend != kind.program());
        return Ok((
            DefaultChoice {
                backend: Some(kind),
                reason,
            },
            Chosen {
                kind,
                path,
                mode: relation(host, kind),
                skipped,
            },
        ));
    }
    if mode != Mode::Any && !skipped.iter().any(|s| s.reason == "not_installed") {
        let which = if mode == Mode::Cross {
            "cross"
        } else {
            "fresh"
        };
        return none(
            format!("none: no allowed backend is {which}"),
            ErrorInfo::new(
                ErrorCode::InvalidArgument,
                format!(
                    "`mode` {which}: no allowed backend fits ({}); change `mode` or `backends`",
                    config.backends_source_for(verb)
                ),
            ),
        );
    }
    let reason = match &pinned {
        Some(p) => format!("none: {p}, and none of them can run"),
        None => "none: no backend is installed".into(),
    };
    none(
        reason,
        missing.unwrap_or_else(|| ErrorInfo::new(ErrorCode::BackendMissing, "no backend found")),
    )
}

/// Where a requested backend came from, for the message when `backends`
/// refuses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    /// The call's `backend`.
    Call,
    /// The job or session `continue_from` names.
    Continued,
    /// `native`, which runs on Codex.
    Native,
    /// `default_backend` or a per-tool `backend` in the config: a
    /// preference that gives way to `mode`.
    Configured,
}

/// The backend to request: the continued job's, else the call's, else the
/// config's, with where it came from. The config's is already one
/// `backends` allows (`Config::backend`), so it counts as the call's.
pub(crate) fn requested(
    continued: Option<BackendKind>,
    call: Option<BackendKind>,
    config: Option<BackendKind>,
) -> Option<(BackendKind, Source)> {
    continued
        .map(|k| (k, Source::Continued))
        .or(call.map(|k| (k, Source::Call)))
        .or(config.map(|k| (k, Source::Configured)))
}

/// The requested backend, or [`default_choice`]. A requested backend that
/// the verb's `backends` list does not allow, or that does not fit `mode`,
/// is refused.
pub(crate) async fn choose_backend(
    requested: Option<(BackendKind, Source)>,
    mode: Mode,
    verb: Verb,
    host: Option<&str>,
    probe: &ProbeConfig,
    config: &crate::config::Config,
) -> Result<Chosen, ErrorInfo> {
    // A configured backend that does not fit `mode` gives way to it.
    let requested = requested.filter(|(kind, source)| {
        !(*source == Source::Configured && mode != Mode::Any && !fits(mode, host, *kind))
    });
    let Some((kind, source)) = requested else {
        return default_choice(host, probe, config, verb, mode)
            .await
            .map(|(_, c)| c)
            .map_err(|(_, e)| e);
    };
    if source == Source::Continued && mode != Mode::Any {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`mode` does not apply with `continue_from`, which resumes an existing session; leave out one of them",
        ));
    }
    if !config.allows_for(verb, kind) {
        let names: Vec<_> = config
            .backends_for(verb)
            .unwrap_or_default()
            .iter()
            .map(|k| k.program())
            .collect();
        let (allowed, kind_name) = (names.join(", "), kind.program());
        let where_ = config.backends_source_for(verb);
        let message = match source {
            Source::Call | Source::Configured => format!(
                "{where_} allows only {allowed}, so {kind_name} is not used; \
                 leave out `backend`, or change the list with secondo_config"
            ),
            Source::Continued => format!(
                "`continue_from` continues a {kind_name} session, which {where_} does not \
                 allow (only {allowed}); change the list with secondo_config to continue it, \
                 or start a new job without `continue_from` and without a `backend` it does \
                 not allow"
            ),
            Source::Native => format!(
                "`native` runs on {kind_name}, but {where_} allows only {allowed}; leave out \
                 `native` and any `backend` it does not allow, or change the list with \
                 secondo_config"
            ),
        };
        return Err(ErrorInfo::new(ErrorCode::InvalidArgument, message));
    }
    if mode != Mode::Any {
        if host_provider(host).is_none() {
            return Err(mode_unknown_host());
        }
        if !fits(mode, host, kind) {
            // Say which argument brought the backend in, so the caller
            // knows what to change (#395).
            let (name, rel) = (kind.program(), relation(host, kind).unwrap_or("unknown"));
            let m = if mode == Mode::Cross {
                "cross"
            } else {
                "fresh"
            };
            let message = match source {
                Source::Call => format!(
                    "`backend` {name} is {rel} here, which contradicts `mode` {m}; leave out \
                     `backend` or `mode`"
                ),
                Source::Configured => format!(
                    "the configured backend {name} is {rel} here, which contradicts `mode` \
                     {m}; leave out `mode`, or pass a `backend` that is {m}"
                ),
                Source::Continued => format!(
                    "`continue_from` continues a {name} session, which is {rel} here and \
                     contradicts `mode` {m}; leave out `mode`"
                ),
                Source::Native => format!(
                    "`native` runs {name}, which is {rel} here and contradicts `mode` {m}; \
                     leave out `mode`, or `native` and any `backend` that is not {m}"
                ),
            };
            return Err(ErrorInfo::new(ErrorCode::InvalidArgument, message));
        }
    }
    let path = executable(kind, probe).map_err(|m| {
        ErrorInfo::new(ErrorCode::BackendMissing, m)
            .next_step(NextStep::tool("secondo_backends", serde_json::json!({})))
            .with_backend(kind)
    })?;
    // A resumed session keeps its context: not `fresh`, whatever the
    // provider.
    let mode = match source {
        Source::Continued => relation(host, kind).filter(|m| *m == "cross"),
        _ => relation(host, kind),
    };
    Ok(Chosen {
        kind,
        path,
        mode,
        skipped: Vec::new(),
    })
}

trait WithBackend {
    fn with_backend(self, kind: BackendKind) -> Self;
}

impl WithBackend for ErrorInfo {
    fn with_backend(mut self, kind: BackendKind) -> Self {
        self.message = format!("{}: {}", kind.program(), self.message);
        self
    }
}

fn ask_prompt(question: &str, context: Option<&str>) -> String {
    let mut prompt = String::from(
        "Another coding agent is asking you for a second opinion. You are in its workspace \
         with read-only access: read files as needed, do not try to change anything. Answer \
         directly and cite files with paths and line numbers where they support the answer.\n\n\
         Question:\n",
    );
    prompt.push_str(question.trim());
    prompt.push('\n');
    if let Some(context) = context.filter(|c| !c.trim().is_empty()) {
        prompt.push_str("\nContext from the asking agent:\n");
        prompt.push_str(context.trim());
        prompt.push('\n');
    }
    prompt
}

/// Make an error's `next_step` that calls `tool` again a complete call:
/// the arguments as sent, with the step's arguments laid over them (a null
/// removes one). `workspace` and `backend` in a step are the earlier job's,
/// used only when the call named none. A step's `from_job` that would
/// replace a different one the call sent leaves no complete call, so the
/// step is dropped. Steps that name another tool are complete already.
pub(crate) fn complete_next_step(
    mut envelope: Envelope,
    tool: &str,
    sent: &serde_json::Value,
) -> Envelope {
    if let Some(step) = envelope
        .error
        .as_mut()
        .and_then(|e| e.next_step.as_mut())
        .filter(|s| s.tool.as_deref() == Some(tool))
        && let (Some(serde_json::Value::Object(change)), serde_json::Value::Object(sent)) =
            (step.arguments.as_ref(), sent)
    {
        let mut call = sent.clone();
        let mut complete = true;
        for (k, v) in change {
            let kept = call.get(k);
            if v.is_null() {
                call.remove(k);
            } else if matches!(k.as_str(), "workspace" | "backend") && kept.is_some() {
            } else if k == "from_job" && kept.is_some_and(|f| f != v) {
                complete = false;
            } else {
                call.insert(k.clone(), v.clone());
            }
        }
        if complete {
            step.arguments = Some(serde_json::Value::Object(call));
        } else if let Some(e) = envelope.error.as_mut() {
            e.next_step = None;
        }
    }
    envelope
}

/// The envelope as structured content, with a Markdown rendering as the
/// text block. Failed calls set `isError`; a running job is not an error.
fn envelope_result(
    envelope: &Envelope,
    supervisor: Option<&Supervisor>,
) -> Result<CallToolResult, tower_mcp::Error> {
    let mut result = CallToolResult::from_serialize(envelope)?;
    result.content = vec![Content::text(render_markdown(envelope, supervisor))];
    result.is_error = !envelope.ok;
    Ok(result)
}

pub(crate) fn render_markdown(envelope: &Envelope, supervisor: Option<&Supervisor>) -> String {
    let mut out = String::new();
    if let Some(job) = &envelope.job {
        let _ = writeln!(
            out,
            "**{}** job `{}` on {}: {}",
            job.kind,
            job.id,
            job.backend,
            job.state.as_str()
        );
    }
    if let Some(error) = &envelope.error {
        let _ = writeln!(
            out,
            "\nError `{}`: {}",
            code_name(error.code),
            error.message
        );
    }
    let delegate = envelope.job.as_ref().filter(|job| job.kind == "delegate");
    if let Some(answer) = envelope
        .result
        .as_ref()
        .and_then(|r| r.get("answer"))
        .and_then(|a| a.as_str())
    {
        let answer = match (delegate, &envelope.result, supervisor) {
            (Some(job), Some(result), Some(supervisor)) => {
                let root = result["chain_root"].as_str().unwrap_or(&job.id);
                let worktree = supervisor.worktree_dir(root);
                delegate_answer(
                    answer,
                    &worktree,
                    result["worktree_subdir"].as_str(),
                    result["branch"].as_str().or(current_ref(result)),
                )
            }
            _ => Cow::Borrowed(answer),
        };
        let _ = writeln!(out, "\n{answer}");
    }
    if let Some(result) = &envelope.result {
        if delegate.is_some() {
            render_delegate_handoff(&mut out, result);
        }
        render_findings(&mut out, result);
        if envelope
            .job
            .as_ref()
            .is_some_and(|job| job.kind == "review")
        {
            render_reviewer_gaps(&mut out, result);
        }
    }
    if let Some(raw) = &envelope.raw {
        let _ = writeln!(out, "\nUnparsed backend output:\n\n```\n{raw}\n```");
    }
    for warning in &envelope.warnings {
        let _ = writeln!(out, "\nWarning: {warning}");
    }
    if let Some(step) = &envelope.next_step
        && let Some(tool) = &step.tool
    {
        let args = step
            .arguments
            .as_ref()
            .map(|a| a.to_string())
            .unwrap_or_default();
        let _ = writeln!(out, "\nStill running. Collect it with `{tool}` {args}.");
    }
    out
}

/// The ref of a delegate result whose commit is still offered: none once
/// the commit is gone and the result falls back to its saved patch.
fn current_ref(result: &serde_json::Value) -> Option<&str> {
    let gone = result["take_uses_saved_patch"].as_bool() == Some(true)
        || (result["take"].is_null() && result["diff"].is_null());
    result["ref"].as_str().filter(|_| !gone)
}

fn render_delegate_handoff(out: &mut String, result: &serde_json::Value) {
    let earlier = result["continued_from"].as_str();
    if let Some(branch) = result["branch"].as_str() {
        let _ = writeln!(out, "\nBranch: {}", code_span(branch));
    }
    if let (Some(reference), Some(commit)) = (current_ref(result), result["commit"].as_str()) {
        let _ = writeln!(
            out,
            "\nCommit: {} (ref {})",
            code_span(commit),
            code_span(reference)
        );
    }
    if let Some(diff) = result["diff"].as_str() {
        if let Some(job) = earlier {
            let _ = writeln!(
                out,
                "\nDiff since job {}: {}",
                code_span(job),
                code_span(diff)
            );
        } else {
            let _ = writeln!(out, "\nDiff: {}", code_span(diff));
        }
    }
    if let Some(note) = result["take_note"].as_str() {
        let _ = writeln!(out, "\n{note}");
    }
    if let Some(commands) = result["take"]
        .as_array()
        .filter(|commands| !commands.is_empty())
    {
        let saved_patch = result["take_uses_saved_patch"].as_bool() == Some(true)
            || (result["branch"].is_null() && result["ref"].is_null());
        let instruction = match (earlier, saved_patch) {
            (Some(_), true) => {
                "To apply this continuation's saved patch, choose one of these commands."
            }
            (Some(_), false) => "To apply the whole delegate chain, choose one of these commands.",
            (None, _) => "To bring in the changes, choose one of these commands:",
        };
        let _ = writeln!(out, "\n{instruction}\n");
        for command in commands.iter().filter_map(serde_json::Value::as_str) {
            let _ = writeln!(out, "- {}", code_span(command));
        }
    }
}

fn code_span(text: &str) -> String {
    let longest = text
        .split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    if longest == 0 {
        format!("{fence}{text}{fence}")
    } else {
        format!("{fence} {text} {fence}")
    }
}

/// Keep Markdown outside worktree links byte for byte. The parser supplies
/// the link spans so examples in code and unrelated links are left alone.
fn delegate_answer<'a>(
    answer: &'a str,
    worktree: &Path,
    worktree_subdir: Option<&str>,
    branch: Option<&str>,
) -> Cow<'a, str> {
    use pulldown_cmark::{Event, Parser, Tag};

    // The backend may resolve a symlink to the state directory. The
    // worktree itself is already gone, so resolve its parent instead.
    let resolved = worktree
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .zip(worktree.file_name())
        .map(|(parent, name)| parent.join(name));
    let cwd = worktree_subdir.map(|subdir| worktree.join(subdir));
    let mut rewritten = String::new();
    let mut cursor = 0;
    for (event, span) in Parser::new(answer).into_offset_iter() {
        let Event::Start(Tag::Link { dest_url, .. }) = event else {
            continue;
        };
        if span.start < cursor {
            continue;
        }
        let target = dest_url.strip_prefix("file://").unwrap_or(&dest_url);
        // File URLs on Windows put a slash before the drive letter.
        let target = if cfg!(windows) && target.as_bytes().get(2) == Some(&b':') {
            target.strip_prefix('/').unwrap_or(target)
        } else {
            target
        };
        let relative = |target: &str| {
            // Resolve only the two spellings of the working-directory
            // placeholder, using the directory recorded when the job ran.
            let target = match target
                .strip_prefix("$PWD/")
                .or_else(|| target.strip_prefix("${PWD}/"))
            {
                Some(path) => Cow::Owned(format!("{}/{path}", cwd.as_ref()?.to_str()?)),
                None => Cow::Borrowed(target),
            };
            let path = Path::new(target.as_ref());
            path.strip_prefix(worktree)
                .ok()
                .or_else(|| path.strip_prefix(resolved.as_ref()?).ok())
                .filter(|path| {
                    !path.as_os_str().is_empty()
                        && !path
                            .components()
                            .any(|c| c == std::path::Component::ParentDir)
                })
                .and_then(Path::to_str)
                .map(|path| path.replace(std::path::MAIN_SEPARATOR, "/"))
        };
        let path = percent_encoding::percent_decode_str(target)
            .decode_utf8()
            .ok()
            .and_then(|target| relative(&target))
            .or_else(|| relative(target));
        let Some(path) = path else { continue };
        rewritten.push_str(&answer[cursor..span.start]);
        rewritten.push_str(&code_span(&path));
        if let Some(branch) = branch {
            let _ = write!(rewritten, " on {}", code_span(branch));
        }
        cursor = span.end;
    }
    if cursor == 0 {
        Cow::Borrowed(answer)
    } else {
        rewritten.push_str(&answer[cursor..]);
        Cow::Owned(rewritten)
    }
}

/// Verdict, findings, assumptions and coverage of a review or challenge.
fn render_findings(out: &mut String, result: &serde_json::Value) {
    let str_of =
        |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    if let Some(verdict) = str_of(result, "verdict") {
        let _ = writeln!(out, "\nVerdict: **{verdict}**");
    }
    if let Some(summary) = str_of(result, "summary") {
        let _ = writeln!(out, "\n{summary}");
    }
    if let Some(findings) = result.get("findings").and_then(|f| f.as_array()) {
        if findings.is_empty() {
            let _ = writeln!(out, "\nNo findings.");
        }
        for f in findings {
            let id = str_of(f, "id").unwrap_or_default();
            let severity = str_of(f, "severity").unwrap_or_default();
            let title = str_of(f, "title").unwrap_or_default();
            let location = match (
                str_of(f, "file"),
                f.get("line_start").and_then(|l| l.as_u64()),
            ) {
                (Some(file), Some(start)) => match f.get("line_end").and_then(|l| l.as_u64()) {
                    Some(end) if end != start => format!(" `{file}:{start}-{end}`"),
                    _ => format!(" `{file}:{start}`"),
                },
                (Some(file), None) => format!(" `{file}`"),
                _ => String::new(),
            };
            let unverified = if f.get("verified") == Some(&serde_json::Value::Bool(false)) {
                " (unverified)"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "\n- **{id} {severity}**{unverified}{location}: {title}"
            );
            if let Some(body) = str_of(f, "body") {
                let _ = writeln!(out, "  {body}");
            }
            if let Some(rec) = str_of(f, "recommendation").filter(|r| !r.is_empty()) {
                let _ = writeln!(out, "  Recommendation: {rec}");
            }
        }
    }
    if let Some(assumptions) = result.get("assumptions").and_then(|a| a.as_array())
        && !assumptions.is_empty()
    {
        let _ = writeln!(out, "\nAssumptions tested:");
        for a in assumptions.iter().filter_map(|a| a.as_str()) {
            let _ = writeln!(out, "- {a}");
        }
    }
    if let Some(coverage) = result.get("coverage") {
        let included = coverage
            .get("files_reviewed")
            .and_then(|f| f.as_array())
            .map_or(0, Vec::len);
        let noun = if included == 1 { "file" } else { "files" };
        let _ = write!(
            out,
            "\nThe prepared diff includes changes from {included} {noun}."
        );
        let skipped = coverage
            .get("files_skipped")
            .and_then(|f| f.as_array())
            .cloned()
            .unwrap_or_default();
        // Files cut out by the size limit can number in the thousands:
        // count them rather than list them.
        let (cut, skipped): (Vec<_>, Vec<_>) = skipped
            .into_iter()
            .partition(|s| str_of(s, "reason").as_deref() == Some("size_limit"));
        if !skipped.is_empty() {
            let list: Vec<String> = skipped
                .iter()
                .map(|s| {
                    format!(
                        "{} ({})",
                        str_of(s, "path").unwrap_or_default(),
                        str_of(s, "reason").unwrap_or_default()
                    )
                })
                .collect();
            let _ = write!(out, " Skipped {}.", list.join(", "));
        }
        if coverage.get("truncated").and_then(|t| t.as_bool()) == Some(true) {
            let _ = write!(out, " The diff was cut at its size limit");
            if !cut.is_empty() {
                let noun = if cut.len() == 1 { "file" } else { "files" };
                let _ = write!(
                    out,
                    ", which left out {} more {noun} (coverage.files_skipped, reason size_limit)",
                    cut.len()
                );
            }
            let _ = write!(out, ".");
        }
        let _ = writeln!(out);
    }
}

fn render_reviewer_gaps(out: &mut String, result: &serde_json::Value) {
    match secondo_backends::findings::reported_coverage_gaps(result) {
        Some([]) => {
            let _ = writeln!(out, "\nThe reviewer reported no coverage gaps.");
        }
        Some(gaps) => {
            let _ = writeln!(out, "\n**Reviewer-reported coverage gaps**");
            for gap in gaps {
                let path = code_span(gap["path"].as_str().unwrap_or_default());
                let status = gap["status"].as_str().unwrap_or_default();
                let reason = gap["reason"].as_str().unwrap_or_default();
                let _ = writeln!(out, "- {path} ({status}). {reason}");
            }
        }
        None => {
            let _ = writeln!(out, "\nReviewer-reported coverage is unknown.");
        }
    }
}

fn code_name(code: ErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn job_status(app: &App, input: JobStatusInput) -> Result<JobStatusOutput, ErrorInfo> {
    refuse_unknown(&input.unknown, "", "")?;
    let sup = app.supervisor()?;
    let jobs = match input.job_id {
        Some(id) => vec![sup.record(&id)?.info],
        None => sup.list(input.running_only, 20)?,
    };
    Ok(JobStatusOutput {
        jobs: jobs
            .into_iter()
            .map(|job| JobStatus {
                progress: sup.progress(&job.id),
                job,
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_depth_that_does_not_parse_counts_as_nested() {
        use std::ffi::OsStr;
        let d = |v: &str| depth_of(Some(OsStr::new(v)));
        assert_eq!(depth_of(None), 0);
        assert_eq!(d(""), 0);
        assert_eq!(d("0"), 0);
        assert_eq!(d("1"), 1);
        assert_eq!(d("2"), 2);
        for bad in ["abc", "-1", "+0", " 0 ", "  ", "1.5", "true", "99999999999"] {
            assert_eq!(d(bad), 1, "{bad:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            assert_eq!(depth_of(Some(OsStr::from_bytes(b"\xff"))), 1);
        }
    }

    #[test]
    fn approved_reviews_render_nonblocking_findings() {
        let mut text = String::new();
        render_findings(
            &mut text,
            &json!({
                "verdict": "approve",
                "summary": "The change can ship.",
                "findings": [{
                    "id": "f-1",
                    "severity": "low",
                    "verified": true,
                    "title": "Cover the retry boundary",
                    "file": "retry.rs",
                    "line_start": 12
                }]
            }),
        );
        assert!(text.contains("Verdict: **approve**"), "{text}");
        assert!(
            text.contains("**f-1 low** `retry.rs:12`: Cover the retry boundary"),
            "{text}"
        );
    }

    #[test]
    fn reviewer_coverage_distinguishes_unknown_from_no_reported_gaps() {
        for result in [
            json!({}),
            json!({"coverage_gaps": null}),
            json!({"coverage_gaps": [{"path": "test.txt", "status": "unknown", "reason": "?"}]}),
        ] {
            let mut out = String::new();
            render_reviewer_gaps(&mut out, &result);
            assert!(
                out.contains("Reviewer-reported coverage is unknown."),
                "{out}"
            );
        }
        let mut out = String::new();
        render_reviewer_gaps(&mut out, &json!({"coverage_gaps": []}));
        assert!(
            out.contains("The reviewer reported no coverage gaps."),
            "{out}"
        );
    }

    #[test]
    fn coverage_text_counts_files_cut_by_the_size_limit() {
        let result = json!({
            "coverage": {
                "files_reviewed": ["big.txt"],
                "files_skipped": [
                    {"path": "logo.png", "reason": "binary"},
                    {"path": "gen/0.txt", "reason": "size_limit"},
                    {"path": "gen/1.txt", "reason": "size_limit"}
                ],
                "truncated": true,
                "diff_bytes": 2_000_000
            }
        });
        let mut out = String::new();
        render_findings(
            &mut out,
            &json!({"findings": [
                {"id": "f-1", "severity": "low", "title": "a", "verified": false},
                {"id": "f-2", "severity": "low", "title": "b", "verified": true}
            ]}),
        );
        assert!(out.contains("**f-1 low** (unverified): a"), "{out}");
        assert!(out.contains("**f-2 low**: b"), "{out}");
        let mut out = String::new();
        render_findings(&mut out, &result);
        assert!(
            out.contains(
                "The prepared diff includes changes from 1 file. Skipped logo.png (binary). The diff was cut at its \
                 size limit, which left out 2 more files (coverage.files_skipped, reason size_limit)."
            ),
            "{out}"
        );
        assert!(!out.contains("gen/0.txt"), "{out}");
    }
    use serde_json::json;
    use tower_mcp::TestClient;

    fn test_app(dir: &Path) -> App {
        App {
            probe: ProbeConfig {
                claude_bin: Some(dir.join("claude-missing")),
                codex_bin: Some(dir.join("codex-missing")),
                codex_home: Some(dir.join("codex-home")),
                anthropic_api_key_set: false,
            },
            supervisor: Supervisor::open(SupervisorConfig::new(dir.join("state"))),
            depth: 0,
            ancestors: Vec::new(),
            default_workspace: dir.to_path_buf(),
            user_config: None,
            setup_paths: crate::hosts::SetupPaths {
                state_dir: Ok(dir.join("state")),
                claude_dir: Some(dir.join("claude")),
                codex_home: Some(dir.join("codex-home")),
            },
        }
    }

    #[tokio::test]
    async fn does_not_advertise_resource_subscriptions() {
        let dir = tempfile::tempdir().unwrap();
        let mut client = TestClient::from_router(router(Arc::new(test_app(dir.path()))));
        let init = client.initialize().await;
        let resources = &init["capabilities"]["resources"];
        assert_eq!(resources["subscribe"], false, "{init}");
        assert_eq!(resources["listChanged"], false, "{init}");
    }

    #[tokio::test]
    async fn lists_tools_with_output_schemas() {
        let dir = tempfile::tempdir().unwrap();
        let mut client = TestClient::from_router(router(Arc::new(test_app(dir.path()))));
        client.initialize().await;
        let tools = client.list_tools().await;
        let names: Vec<_> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(
            names,
            vec![
                "secondo_ask",
                "secondo_backends",
                "secondo_challenge",
                "secondo_config",
                "secondo_delegate",
                "secondo_dismiss",
                "secondo_job_cancel",
                "secondo_job_result",
                "secondo_job_status",
                "secondo_review",
            ]
        );
        for tool in &tools {
            assert!(tool["outputSchema"].is_object(), "{}", tool["name"]);
        }
        let backends = tools
            .iter()
            .find(|t| t["name"] == "secondo_backends")
            .unwrap();
        assert_eq!(backends["annotations"]["readOnlyHint"], true);
    }

    #[tokio::test]
    async fn secondo_backends_reports_both_backends() {
        let dir = tempfile::tempdir().unwrap();
        let mut client = TestClient::from_router(router(Arc::new(test_app(dir.path()))));
        client.initialize().await;
        let result = client.call_tool_json("secondo_backends", json!({})).await;
        let backends = result["backends"].as_array().expect("backends array");
        let names: Vec<_> = backends.iter().map(|b| b["backend"].clone()).collect();
        assert_eq!(names, vec![json!("claude"), json!("codex")]);
        for b in backends {
            assert_eq!(b["installed"], false);
            assert_eq!(b["auth"]["state"], "unknown");
        }
        let report = result["setup"]["report"].as_str().unwrap();
        assert!(
            report.contains("state:") && report.contains("codex plugin:"),
            "{report}"
        );
        assert!(report.contains("not installed (optional)"), "{report}");
        assert_eq!(result["setup"]["actions"], json!([]));
    }

    #[tokio::test]
    async fn config_edit_refreshes_user_limits_with_an_invalid_default_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(
            dir.path().join(crate::config::REPO_FILE),
            "wait_seconds = [",
        )
        .unwrap();
        let user = dir.path().join("config.toml");
        std::fs::write(&user, "idle_timeout_seconds = 15\n").unwrap();

        let mut app = test_app(dir.path());
        app.user_config = Some(user.clone());
        let sup = Arc::clone(app.supervisor().unwrap());
        sup.set_limits(sup.max_jobs(), Duration::from_millis(15));
        let mut client = TestClient::from_router(router(Arc::new(app)));
        client.initialize().await;

        let changed = client
            .call_tool_json(
                "secondo_config",
                json!({
                    "workspace": other,
                    "set": {"key": "idle_timeout_seconds", "value": 1}
                }),
            )
            .await;
        assert_eq!(changed["ok"], true, "{changed}");
        assert_eq!(changed["changed"]["after"], 1, "{changed}");
        let user_config = crate::config::load(Some(&user), None).unwrap();
        assert_eq!(sup.idle_timeout(), limits(&user_config).1);

        let invalid = client
            .call_tool("secondo_ask", json!({"question": "why?"}))
            .await;
        assert!(invalid.is_error);
        let invalid = invalid.structured_content.unwrap();
        let message = invalid["error"]["message"].as_str().unwrap();
        assert!(message.contains(crate::config::REPO_FILE), "{invalid}");
    }

    #[tokio::test]
    async fn ask_with_no_backend_is_backend_missing() {
        let dir = tempfile::tempdir().unwrap();
        let mut client = TestClient::from_router(router(Arc::new(test_app(dir.path()))));
        client.initialize().await;
        let result = client
            .call_tool("secondo_ask", json!({"question": "why?"}))
            .await;
        assert!(result.is_error);
        let v = result.structured_content.unwrap();
        assert_eq!(v["error"]["code"], "backend_missing");
        assert_eq!(v["error"]["next_step"]["tool"], "secondo_backends");
    }

    #[tokio::test]
    async fn a_broken_state_dir_is_a_setup_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(dir.path());
        app.supervisor = Err("SECONDO_STATE_DIR must be an absolute path, not rel".into());
        let mut client = TestClient::from_router(router(Arc::new(app)));
        client.initialize().await;
        let result = client
            .call_tool(
                "secondo_ask",
                json!({"question": "why?", "backend": "claude"}),
            )
            .await;
        assert!(result.is_error);
        let v = result.structured_content.unwrap();
        assert_eq!(v["error"]["code"], "setup_error", "{v}");
        assert_eq!(v["error"]["retryable"], false, "{v}");
        assert_eq!(v["error"]["next_step"]["tool"], "secondo_backends", "{v}");
    }

    #[tokio::test]
    async fn bad_arguments_are_invalid_argument_envelopes() {
        let dir = tempfile::tempdir().unwrap();
        let mut client = TestClient::from_router(router(Arc::new(test_app(dir.path()))));
        client.initialize().await;
        for (tool, args, needle) in [
            ("secondo_ask", json!({}), "question"),
            ("secondo_job_result", json!({}), "job_id"),
            (
                "secondo_job_cancel",
                json!({"job_id": 5}),
                "expected a string",
            ),
            (
                "secondo_review",
                json!({"target": "uncommitted"}),
                "uncommitted",
            ),
            (
                "secondo_ask",
                json!({"question": "q", "wait_seconds": "5"}),
                "expected u64",
            ),
        ] {
            let result = client.call_tool(tool, args.clone()).await;
            assert!(result.is_error, "{tool} {args}");
            let envelope = result.structured_content.expect("an envelope");
            assert_eq!(envelope["ok"], false, "{tool} {args}: {envelope}");
            assert_eq!(envelope["error"]["code"], "invalid_argument", "{envelope}");
            assert_eq!(envelope["error"]["retryable"], false, "{envelope}");
            let message = envelope["error"]["message"].as_str().unwrap();
            assert!(message.contains(needle), "{tool} {args}: {message}");
        }

        // Null for an optional argument is read as absent.
        let response = client
            .send_request(
                "tools/call",
                Some(json!({"name": "secondo_job_status", "arguments": {"running_only": null}})),
            )
            .await;
        assert_eq!(response["isError"], serde_json::Value::Null, "{response}");
        assert!(
            response["structuredContent"]["jobs"].is_array(),
            "{response}"
        );
    }

    #[tokio::test]
    async fn config_set_null_removes_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.toml");
        std::fs::write(&user, "wait_seconds = 60\n\n[claude]\nmodel = \"opus\"\n").unwrap();
        let mut app = test_app(dir.path());
        app.user_config = Some(user.clone());
        let mut client = TestClient::from_router(router(Arc::new(app)));
        client.initialize().await;
        for set in [
            json!({"key": "claude.model", "value": null}),
            json!({"key": "wait_seconds"}),
        ] {
            let result = client
                .call_tool("secondo_config", json!({ "set": set }))
                .await;
            let content = result.structured_content.unwrap();
            assert!(!result.is_error, "{set}: {content}");
            assert_eq!(
                content["changed"]["after"],
                serde_json::Value::Null,
                "{content}"
            );
        }
        let text = std::fs::read_to_string(&user).unwrap();
        assert!(
            !text.contains("model") && !text.contains("wait_seconds"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_call_with_no_arguments_is_an_empty_object() {
        let dir = tempfile::tempdir().unwrap();
        let mut client = TestClient::from_router(router(Arc::new(test_app(dir.path()))));
        client.initialize().await;
        let call = |name: &str| json!({"name": name});

        // Every argument is optional: lists recent jobs.
        let response = client
            .send_request("tools/call", Some(call("secondo_job_status")))
            .await;
        assert_eq!(response["isError"], serde_json::Value::Null, "{response}");
        assert!(
            response["structuredContent"]["jobs"].is_array(),
            "{response}"
        );
        let response = client
            .send_request("tools/call", Some(call("secondo_config")))
            .await;
        assert!(
            response["structuredContent"]["files"].is_array(),
            "{response}"
        );

        // Required arguments are named, not reported as a null type error.
        for (tool, field) in [
            ("secondo_ask", "question"),
            ("secondo_challenge", "subject"),
            ("secondo_delegate", "task"),
            ("secondo_job_result", "job_id"),
            ("secondo_job_cancel", "job_id"),
            ("secondo_dismiss", "job_id"),
        ] {
            let response = client.send_request("tools/call", Some(call(tool))).await;
            let text = response.to_string();
            assert!(!text.contains("invalid type: null"), "{tool}: {text}");
            assert!(text.contains(field), "{tool}: {text}");
        }
    }

    #[tokio::test]
    async fn unknown_arguments_are_refused_and_schemas_are_closed() {
        let dir = tempfile::tempdir().unwrap();
        let mut client = TestClient::from_router(router(Arc::new(test_app(dir.path()))));
        client.initialize().await;
        for tool in client.list_tools().await {
            let name = tool["name"].as_str().unwrap().to_string();
            assert_eq!(
                tool["inputSchema"]["additionalProperties"], false,
                "{name}: {}",
                tool["inputSchema"]
            );
        }
        // A call with no arguments at all (JSON null) still works.
        let response = client
            .send_request("tools/call", Some(json!({"name": "secondo_backends"})))
            .await;
        assert_eq!(response["isError"], serde_json::Value::Null, "{response}");
        assert!(
            response["structuredContent"]["backends"].is_array(),
            "{response}"
        );

        let review = client.list_tools().await;
        let review = review
            .iter()
            .find(|t| t["name"] == "secondo_review")
            .unwrap();
        assert!(
            review["inputSchema"]["properties"]["backend"].is_object(),
            "flattened arguments stay in the schema: {}",
            review["inputSchema"]
        );

        let code_and_message = |v: serde_json::Value| {
            (
                v["error"]["code"].as_str().unwrap_or_default().to_string(),
                v["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        };
        let result = client
            .call_tool(
                "secondo_challenge",
                json!({"subject": {"kind": "changes", "target": "working_tree"},
                    "base": "main", "backend": "claude"}),
            )
            .await;
        assert!(result.is_error);
        let (code, message) = code_and_message(result.structured_content.unwrap());
        assert_eq!(code, "invalid_argument");
        assert!(
            message.contains("`base`") && message.contains("inside `subject`"),
            "{message}"
        );

        let result = client
            .call_tool(
                "secondo_challenge",
                json!({"subject": {"kind": "changes", "text": "t"}, "backend": "claude"}),
            )
            .await;
        let (code, message) = code_and_message(result.structured_content.unwrap());
        assert_eq!(code, "invalid_argument");
        assert!(message.contains("`subject.kind`"), "{message}");

        // Both levels are named together.
        let result = client
            .call_tool(
                "secondo_challenge",
                json!({"subject": {"kind": "x", "text": "t"}, "zz": 1, "backend": "claude"}),
            )
            .await;
        let (_, message) = code_and_message(result.structured_content.unwrap());
        assert!(
            message.contains("`zz`") && message.contains("`subject.kind`"),
            "{message}"
        );

        // A subject field with no subject at all still gets the hint.
        for args in [
            json!({"text": "plan"}),
            json!({"text": "plan", "subject": null}),
        ] {
            let result = client.call_tool("secondo_challenge", args.clone()).await;
            assert!(result.is_error, "{args}");
            let (code, message) = code_and_message(result.structured_content.unwrap());
            assert_eq!(code, "invalid_argument", "{args}: {message}");
            assert!(message.contains("inside `subject`"), "{args}: {message}");
        }
        let result = client.call_tool("secondo_challenge", json!({})).await;
        let (code, message) = code_and_message(result.structured_content.unwrap());
        assert_eq!(code, "invalid_argument");
        assert!(message.contains("`subject` is required"), "{message}");
        let tools = client.list_tools().await;
        let challenge = tools
            .iter()
            .find(|t| t["name"] == "secondo_challenge")
            .unwrap();
        assert!(
            challenge["inputSchema"]["required"]
                .as_array()
                .is_some_and(|r| r.iter().any(|v| v == "subject")),
            "subject stays required in the schema: {}",
            challenge["inputSchema"]
        );

        for (tool, args) in [
            (
                "secondo_ask",
                json!({"question": "q", "backend": "claude", "qestion": 1}),
            ),
            (
                "secondo_review",
                json!({"backend": "claude", "taget": "staged"}),
            ),
            (
                "secondo_job_status",
                json!({"job_id": "j-nope", "bogus_arg": 1}),
            ),
            (
                "secondo_job_result",
                json!({"job_id": "j-nope", "bogus_arg": 1}),
            ),
            (
                "secondo_job_cancel",
                json!({"job_id": "j-nope", "bogus_arg": 1}),
            ),
            ("secondo_backends", json!({"bogus": 1})),
        ] {
            let result = client.call_tool(tool, args).await;
            assert!(result.is_error, "{tool}");
            let (code, message) = code_and_message(result.structured_content.unwrap());
            assert_eq!(code, "invalid_argument", "{tool}: {message}");
            assert!(
                message.starts_with("unknown argument `"),
                "{tool}: {message}"
            );
        }
        // Another tool's name for the working directory points at `workspace`.
        let result = client
            .call_tool("secondo_ask", json!({"question": "q", "cwd": "/tmp"}))
            .await;
        let (code, message) = code_and_message(result.structured_content.unwrap());
        assert_eq!(code, "invalid_argument");
        assert!(message.contains("is `workspace`"), "{message}");
        // A tool without `workspace` does not suggest it.
        let result = client
            .call_tool("secondo_job_status", json!({"cwd": "/tmp"}))
            .await;
        let (_, message) = code_and_message(result.structured_content.unwrap());
        assert!(!message.contains("workspace"), "{message}");
    }

    #[tokio::test]
    async fn ask_refuses_inside_a_job() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(dir.path());
        app.depth = 1;
        let mut client = TestClient::from_router(router(Arc::new(app)));
        client.initialize().await;
        let result = client
            .call_tool("secondo_ask", json!({"question": "why?"}))
            .await;
        assert!(result.is_error);
        assert_eq!(
            result.structured_content.unwrap()["error"]["code"],
            "recursion_refused"
        );
    }

    #[tokio::test]
    async fn config_set_refuses_inside_a_job() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.toml");
        let mut app = test_app(dir.path());
        app.user_config = Some(user.clone());
        app.depth = 1;
        let mut client = TestClient::from_router(router(Arc::new(app)));
        client.initialize().await;
        let result = client
            .call_tool(
                "secondo_config",
                json!({"set": {"key": "allow_full_access", "value": true}}),
            )
            .await;
        assert!(result.is_error);
        let content = result.structured_content.unwrap();
        assert_eq!(content["error"]["code"], "recursion_refused", "{content}");
        assert!(
            content["error"]["message"]
                .as_str()
                .unwrap()
                .contains("does not change config"),
            "{content}"
        );
        assert!(!user.exists(), "nothing was written");
        // Reading still works.
        let result = client.call_tool("secondo_config", json!({})).await;
        assert!(!result.is_error, "{:?}", result.structured_content);
    }

    /// #585: the calling agent cannot turn on what only the user may. The
    /// refusal gives the file and the line, and reading still works.
    #[tokio::test]
    async fn config_set_refuses_the_keys_only_the_user_turns_on() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.toml");
        let mut app = test_app(dir.path());
        app.user_config = Some(user.clone());
        let mut client = TestClient::from_router(router(Arc::new(app)));
        client.initialize().await;
        for key in ["allow_extra_args", "allow_full_access"] {
            for file in ["user", "repository"] {
                let result = client
                    .call_tool(
                        "secondo_config",
                        json!({"set": {"key": key, "value": true, "file": file}}),
                    )
                    .await;
                assert!(result.is_error, "{key} in {file}");
                let content = result.structured_content.unwrap();
                assert_eq!(content["error"]["code"], "invalid_argument", "{content}");
                let message = content["error"]["message"].as_str().unwrap();
                assert!(message.contains("ask the user"), "{message}");
                assert!(message.contains(&format!("{key} = true")), "{message}");
                assert!(message.contains(&user.display().to_string()), "{message}");
                assert!(content["changed"].is_null(), "{content}");
            }
        }
        assert!(!user.exists(), "nothing was written");
        assert!(!dir.path().join(".secondo.toml").exists());

        // The user's own line is read back.
        std::fs::write(&user, "allow_extra_args = true\n").unwrap();
        let result = client.call_tool("secondo_config", json!({})).await;
        assert!(!result.is_error, "{:?}", result.structured_content);
        let content = result.structured_content.unwrap();
        let settings = content["settings"].as_array().unwrap();
        assert!(
            settings
                .iter()
                .any(|s| s["key"] == "allow_extra_args" && s["value"] == true),
            "{content}"
        );
    }

    #[tokio::test]
    async fn ask_refuses_when_an_ancestor_is_a_running_job() {
        use secondo_core::db::Db;
        use secondo_core::{JobInfo, JobState, Resolved};
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(dir.path());
        // Pretend this test's parent process is a job's backend that
        // dropped SECONDO_DEPTH.
        let parent = secondo_core::parent_pid().unwrap();
        app.ancestors = vec![parent];
        let db = Db::open(&dir.path().join("state").join("state.db")).unwrap();
        db.register_server("s-other", 1, None, None, None, i64::MAX / 2)
            .unwrap();
        let info = JobInfo {
            id: "j-outer".into(),
            kind: "ask".into(),
            state: JobState::Running,
            backend: "codex".into(),
            workspace: "/tmp".into(),
            resolved: Resolved::default(),
            session: None,
            host_session: None,
            created_at: "2026-12-19T00:00:00Z".into(),
            duration_ms: None,
        };
        assert!(db.insert_job_within_limit(&info, "s-other", 99, 0).unwrap());
        let started = secondo_core::start_time(parent);
        db.set_pid("j-outer", parent, started.as_deref()).unwrap();

        let mut client = TestClient::from_router(router(Arc::new(app)));
        client.initialize().await;
        let result = client
            .call_tool("secondo_ask", json!({"question": "why?"}))
            .await;
        assert!(result.is_error);
        let content = result.structured_content.unwrap();
        assert_eq!(content["error"]["code"], "recursion_refused", "{content}");
        assert!(
            content["error"]["message"]
                .as_str()
                .unwrap()
                .contains("j-outer"),
            "{content}"
        );

        // A reused PID (another start time) is not that job.
        db.set_pid("j-outer", parent, Some("not-this-process"))
            .unwrap();
        let result = client
            .call_tool("secondo_ask", json!({"question": "why?"}))
            .await;
        let content = result.structured_content.unwrap();
        assert_ne!(content["error"]["code"], "recursion_refused", "{content}");
    }

    #[tokio::test]
    async fn relative_workspace_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut client = TestClient::from_router(router(Arc::new(test_app(dir.path()))));
        client.initialize().await;
        let result = client
            .call_tool(
                "secondo_ask",
                json!({"question": "why?", "workspace": "relative/dir"}),
            )
            .await;
        assert_eq!(
            result.structured_content.unwrap()["error"]["code"],
            "workspace_unresolved"
        );
    }

    #[tokio::test]
    async fn unknown_job_is_job_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let mut client = TestClient::from_router(router(Arc::new(test_app(dir.path()))));
        client.initialize().await;
        let result = client
            .call_tool("secondo_job_result", json!({"job_id": "j-nope"}))
            .await;
        assert!(result.is_error);
        assert_eq!(
            result.structured_content.unwrap()["error"]["code"],
            "job_not_found"
        );
    }

    fn codex_wrapper_env_set() -> bool {
        ["OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN"]
            .iter()
            .any(|v| std::env::var_os(v).is_some_and(|v| !v.is_empty()))
    }

    #[tokio::test]
    async fn the_default_backend_is_installed_signed_in_and_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let codex = dir.path().join("codex");
        let claude = dir.path().join("claude");
        std::fs::write(&codex, "").unwrap();
        std::fs::write(&claude, "").unwrap();
        let home = dir.path().join("codex-home");
        std::fs::create_dir_all(&home).unwrap();
        let all = crate::config::Config::default();
        // Only codex installed: chosen whatever the host, even signed out
        // (an empty CODEX_HOME has no login).
        let only_codex = ProbeConfig {
            claude_bin: Some(dir.path().join("missing")),
            codex_bin: Some(codex.clone()),
            codex_home: Some(home.clone()),
            anthropic_api_key_set: false,
        };
        for host in ["codex-mcp-client", "claude-code"] {
            let chosen =
                choose_backend(None, Mode::Any, Verb::Review, Some(host), &only_codex, &all)
                    .await
                    .unwrap();
            assert_eq!(chosen.kind, BackendKind::Codex);
        }
        let err = choose_backend(
            Some((BackendKind::Claude, Source::Call)),
            Mode::Any,
            Verb::Review,
            None,
            &only_codex,
            &all,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::BackendMissing);

        // A Codex key in the environment counts as signed in; the rest
        // needs none.
        if codex_wrapper_env_set() {
            return;
        }
        // Both installed, codex signed out: Claude Code from Claude Code.
        let both = ProbeConfig {
            claude_bin: Some(claude),
            ..only_codex
        };
        let (choice, chosen) =
            default_choice(Some("claude-code"), &both, &all, Verb::Review, Mode::Any)
                .await
                .unwrap();
        assert_eq!(choice.backend, Some(BackendKind::Claude));
        assert_eq!(chosen.mode, Some("fresh"));
        assert_eq!(chosen.skipped[0].backend, "codex");
        assert_eq!(chosen.skipped[0].reason, "signed_out");
        assert!(
            choice.reason.contains("codex is signed out"),
            "{}",
            choice.reason
        );

        // `backends` allows only Codex: a call naming Claude is refused.
        let pinned: crate::config::File = toml::from_str("backends = [\"codex\"]").unwrap();
        let pinned = crate::config::Config::from_file(pinned);
        let (choice, chosen) = default_choice(
            Some("codex-mcp-client"),
            &both,
            &pinned,
            Verb::Review,
            Mode::Any,
        )
        .await
        .unwrap();
        assert_eq!(chosen.mode, Some("fresh"));
        assert_eq!(chosen.skipped[0].reason, "not_allowed");
        assert_eq!(choice.backend, Some(BackendKind::Codex));
        assert!(
            choice
                .reason
                .contains("`backends` in the secondo config allows only codex"),
            "{}",
            choice.reason
        );
        // The verb's own list decides, and is the one named (#394).
        let per_verb: crate::config::File =
            toml::from_str("backends = [\"codex\"]\n[review]\nbackends = [\"claude\"]\n").unwrap();
        let per_verb = crate::config::Config::from_file(per_verb);
        let (choice, _) = default_choice(
            Some("claude-code"),
            &both,
            &per_verb,
            Verb::Review,
            Mode::Any,
        )
        .await
        .unwrap();
        assert_eq!(choice.backend, Some(BackendKind::Claude));
        assert!(
            choice
                .reason
                .contains("`review.backends` in the secondo config allows only claude")
                && !choice.reason.contains("in that order"),
            "{}",
            choice.reason
        );
        // A list of more than one reads as an order; a repeat counts once.
        let two: crate::config::File =
            toml::from_str("[review]\nbackends = [\"claude\", \"codex\", \"claude\"]\n").unwrap();
        let two = crate::config::Config::from_file(two);
        let (choice, _) = default_choice(Some("claude-code"), &both, &two, Verb::Review, Mode::Any)
            .await
            .unwrap();
        assert!(
            choice.reason.contains(
                "`review.backends` in the secondo config allows claude, codex, in that order"
            ),
            "{}",
            choice.reason
        );
        let err = choose_backend(
            Some((BackendKind::Claude, Source::Call)),
            Mode::Any,
            Verb::Review,
            None,
            &both,
            &pinned,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument);
        assert!(err.message.contains("allows only codex"), "{}", err.message);
        assert!(
            err.message.contains("leave out `backend`"),
            "{}",
            err.message
        );
        // A continued job names no `backend` to leave out (#382).
        let err = choose_backend(
            requested(Some(BackendKind::Claude), None, None),
            Mode::Any,
            Verb::Review,
            None,
            &both,
            &pinned,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument);
        assert!(
            err.message.contains("claude")
                && err.message.contains("without `continue_from`")
                && err.message.contains("continues a claude session")
                && !err.message.contains("leave out"),
            "{}",
            err.message
        );

        // The list order is the preference, per verb over the global list.
        let ordered: crate::config::File =
            toml::from_str("backends = [\"claude\", \"codex\"]\n[ask]\nbackends = [\"codex\"]\n")
                .unwrap();
        let ordered = crate::config::Config::from_file(ordered);
        // Make Codex signed in for this part.
        std::fs::write(
            home.join("auth.json"),
            r#"{"auth_mode":"chatgpt","tokens":{"id_token":"x"}}"#,
        )
        .unwrap();
        let signed_in = ProbeConfig {
            codex_bin: Some(dir.path().join("codex2")),
            ..both.clone()
        };
        std::fs::copy(&codex, dir.path().join("codex2")).unwrap();
        let review = choose_backend(
            None,
            Mode::Any,
            Verb::Review,
            Some("claude-code"),
            &signed_in,
            &ordered,
        )
        .await
        .unwrap();
        assert_eq!(
            review.kind,
            BackendKind::Claude,
            "list order, not host order"
        );
        let ask = choose_backend(
            None,
            Mode::Any,
            Verb::Ask,
            Some("claude-code"),
            &signed_in,
            &ordered,
        )
        .await
        .unwrap();
        assert_eq!(ask.kind, BackendKind::Codex);
        let err = choose_backend(
            Some((BackendKind::Claude, Source::Call)),
            Mode::Any,
            Verb::Ask,
            None,
            &signed_in,
            &ordered,
        )
        .await
        .unwrap_err();
        assert!(err.message.contains("`ask.backends`"), "{}", err.message);

        // `mode` narrows the choice; a contradiction or an unknown host is
        // refused.
        let cross = choose_backend(
            None,
            Mode::Cross,
            Verb::Review,
            Some("claude-code"),
            &signed_in,
            &ordered,
        )
        .await
        .unwrap();
        assert_eq!(
            (cross.kind, cross.mode),
            (BackendKind::Codex, Some("cross"))
        );
        assert_eq!(cross.skipped[0].reason, "mode");
        let fresh = choose_backend(
            None,
            Mode::Fresh,
            Verb::Review,
            Some("codex-mcp-client"),
            &signed_in,
            &all,
        )
        .await
        .unwrap();
        assert_eq!(fresh.kind, BackendKind::Codex);
        for (requested, host) in [
            (
                Some((BackendKind::Claude, Source::Call)),
                Some("claude-code"),
            ),
            (None, None),
        ] {
            let err = choose_backend(requested, Mode::Cross, Verb::Review, host, &signed_in, &all)
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidArgument, "{}", err.message);
        }
        let err = choose_backend(
            None,
            Mode::Cross,
            Verb::Ask,
            Some("codex-mcp-client"),
            &signed_in,
            &ordered,
        )
        .await
        .unwrap_err();
        assert!(
            err.message.contains("no allowed backend fits"),
            "{}",
            err.message
        );

        // A configured backend gives way to `mode`; a continuation does not
        // take one.
        let configured: crate::config::File =
            toml::from_str("default_backend = \"claude\"").unwrap();
        let configured = crate::config::Config::from_file(configured);
        let chosen = choose_backend(
            requested(None, None, configured.backend(Verb::Review)),
            Mode::Cross,
            Verb::Review,
            Some("claude-code"),
            &signed_in,
            &configured,
        )
        .await
        .unwrap();
        assert_eq!(chosen.kind, BackendKind::Codex);
        let err = choose_backend(
            requested(Some(BackendKind::Claude), None, None),
            Mode::Fresh,
            Verb::Ask,
            Some("claude-code"),
            &signed_in,
            &all,
        )
        .await
        .unwrap_err();
        assert!(err.message.contains("continue_from"), "{}", err.message);
        // A same-provider continuation keeps its context: not `fresh`.
        let continued = choose_backend(
            requested(Some(BackendKind::Claude), None, None),
            Mode::Any,
            Verb::Ask,
            Some("claude-code"),
            &signed_in,
            &all,
        )
        .await
        .unwrap();
        assert_eq!(continued.mode, None);

        // `mode: cross` with the only cross backend signed out and Claude
        // usable is refused, not run signed out.
        let err = choose_backend(
            None,
            Mode::Cross,
            Verb::Review,
            Some("claude-code"),
            &both,
            &all,
        )
        .await
        .unwrap_err();
        assert!(err.message.contains("signed out"), "{}", err.message);
    }

    #[test]
    fn the_continued_job_wins_then_the_call_then_the_config() {
        use BackendKind::{Claude, Codex};
        assert_eq!(
            requested(Some(Codex), Some(Claude), Some(Claude)),
            Some((Codex, Source::Continued))
        );
        assert_eq!(
            requested(None, Some(Claude), Some(Codex)),
            Some((Claude, Source::Call))
        );
        assert_eq!(
            requested(None, None, Some(Codex)),
            Some((Codex, Source::Configured))
        );
        assert_eq!(requested(None, None, None), None);
    }
}
