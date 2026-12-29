//! `secondo_review` and `secondo_challenge`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use schemars::JsonSchema;
use secondo_backends::BackendKind;
use secondo_backends::ask::{
    AskRequest, GitReads, NativeReviewRequest, NativeTarget, Structured, ask_job, native_review_job,
};
use secondo_backends::findings::{self, Subject};
use secondo_core::git::{self, DEFAULT_MAX_DIFF_BYTES, Prepared, Target, TargetKind};
use secondo_core::{Envelope, ErrorCode, ErrorInfo, JobRequest, Supervisor};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tower_mcp::extract::Context;

use crate::config::{Config, Verb};
use crate::serve::{
    App, DEFAULT_TIMEOUT_SECONDS, SandboxMode, Source, Unknown, check_extra_args, check_sandbox,
    choose_backend, progress_reporter, refuse_inside_job, refuse_unknown, refuse_unknown_names,
    requested, resolve_workspace, slot_wait, unknown_names, wait_duration,
};

/// Arguments of `secondo_review`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub struct ReviewInput {
    /// What to review: `working_tree` (default: uncommitted changes plus
    /// untracked files), `staged`, `branch` (against `base`) or `commit`.
    #[serde(default)]
    pub target: Option<TargetKind>,
    /// Base ref for `branch`, such as `main` or `origin/main`.
    #[serde(default)]
    pub base: Option<String>,
    /// The commit for `commit`. Defaults to `HEAD`.
    #[serde(default)]
    pub commit: Option<String>,
    /// What to look at hardest, such as "error handling" or "the migration".
    #[serde(default)]
    pub focus: Option<String>,
    /// Keep at most this many findings. No limit by default.
    #[serde(default)]
    pub max_findings: Option<usize>,
    /// Codex only: run Codex's built-in reviewer (`codex exec review`) on the
    /// snapshot instead of secondo's review prompt. Its findings are mapped
    /// into the same schema, without confidence or recommendation. `focus`
    /// cannot be passed to it.
    #[serde(default)]
    pub native: Option<bool>,
    /// Diff size limit in bytes (default 1 MiB). Past it the diff is cut,
    /// `coverage.truncated` is set, and files the cut left out are skipped
    /// with reason `size_limit`.
    #[serde(default)]
    pub max_diff_bytes: Option<u64>,
    #[serde(flatten)]
    pub common: Common,
}

/// Arguments every read-only verb shares.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct Common {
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
    /// Absolute path of the repository or directory. Defaults to the
    /// server's working directory.
    #[serde(default)]
    pub workspace: Option<String>,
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
    /// Extra text for the backend, such as the goal or the constraints.
    #[serde(default)]
    pub context: Option<String>,
    /// Files packed into the prompt, relative to the workspace or absolute.
    /// Each is cut at 256 KiB and the total at 1 MiB.
    #[serde(default)]
    pub context_paths: Option<Vec<String>>,
    /// A finished job whose result is added to the prompt.
    #[serde(default)]
    pub from_job: Option<String>,
    /// Resume a backend session: a secondo job ID (j-...) or a backend
    /// session ID (which needs `backend`). Not for reviews, which are not
    /// kept.
    #[serde(default)]
    pub continue_from: Option<String>,
    /// Extra CLI arguments, appended as given. Refused unless the user
    /// config sets `allow_extra_args = true`.
    #[serde(default)]
    pub extra_args: Option<Vec<String>>,
    /// `read_only` (default) or `inherit`, which leaves the sandbox to the
    /// CLI's own config. `inherit` is accepted only where the backend runs
    /// in a temporary snapshot (review, challenge of git changes).
    #[serde(default)]
    pub sandbox: Option<SandboxMode>,
    /// Arguments this tool does not have; refused before anything runs.
    #[serde(flatten)]
    #[schemars(skip)]
    pub unknown: Unknown,
}

impl Common {
    /// Fill what the call left out from the config, and check `extra_args`.
    pub(crate) fn apply(
        &mut self,
        config: &Config,
        verb: Verb,
        backend: BackendKind,
    ) -> Result<(), ErrorInfo> {
        let d = config.backend_defaults(verb, backend);
        self.model = self.model.take().or(d.model);
        self.effort = self.effort.take().or(d.effort);
        self.profile = self.profile.take().or(d.profile);
        self.wait_seconds = self.wait_seconds.or(config.wait_seconds(verb));
        self.timeout_seconds = self.timeout_seconds.or(config.timeout_seconds(verb));
        self.extra_args = Some(check_extra_args(config, self.extra_args.take())?);
        Ok(())
    }
}

/// What `secondo_challenge` argues against. Give exactly one of `text`,
/// `paths` or `target`.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub struct SubjectInput {
    /// A plan, a decision or a claim, as text.
    #[serde(default)]
    pub text: Option<String>,
    /// Files to read, relative to the workspace or absolute.
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    /// A git target, as in `secondo_review`.
    #[serde(default)]
    pub target: Option<TargetKind>,
    /// Base ref for `target: branch`.
    #[serde(default)]
    pub base: Option<String>,
    /// The commit for `target: commit`. Defaults to `HEAD`.
    #[serde(default)]
    pub commit: Option<String>,
    /// Arguments this tool does not have; refused before anything runs.
    #[serde(flatten)]
    #[schemars(skip)]
    pub unknown: Unknown,
}

/// Arguments of `secondo_challenge`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false, "required" = ["subject"]))]
pub struct ChallengeInput {
    /// What to argue against.
    // Optional to serde so a missing subject reaches the hint in
    // start_challenge; the container attribute keeps it required in the
    // schema.
    #[serde(default)]
    pub subject: Option<SubjectInput>,
    /// What to press on hardest.
    #[serde(default)]
    pub focus: Option<String>,
    /// Keep at most this many findings. No limit by default.
    #[serde(default)]
    pub max_findings: Option<usize>,
    #[serde(flatten)]
    pub common: Common,
}

fn target_from(
    kind: Option<TargetKind>,
    base: Option<String>,
    commit: Option<String>,
) -> Result<Target, ErrorInfo> {
    let kind = kind.unwrap_or(TargetKind::WorkingTree);
    // An argument the target ignores would review something the caller did
    // not ask for.
    let present = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
    if present(&base) && kind != TargetKind::Branch {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`base` is used only with `target: branch`; add `target: branch` or drop `base`",
        ));
    }
    if present(&commit) && kind != TargetKind::Commit {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`commit` is used only with `target: commit`; add `target: commit` or drop `commit`",
        ));
    }
    Ok(match kind {
        TargetKind::WorkingTree => Target::WorkingTree,
        TargetKind::Staged => Target::Staged,
        TargetKind::Branch => Target::Branch {
            base: base.filter(|b| !b.trim().is_empty()).ok_or_else(|| {
                ErrorInfo::new(
                    ErrorCode::InvalidArgument,
                    "`target: branch` needs `base`, such as `main`",
                )
            })?,
        },
        TargetKind::Commit => Target::Commit {
            rev: commit.unwrap_or_else(|| "HEAD".to_string()),
        },
    })
}

/// A job ID, its directory and its worktree path, reserved before the job
/// starts so the snapshot can be prepared into them.
struct Slot {
    id: String,
    dir: PathBuf,
    worktree: PathBuf,
}

fn slot(sup: &Supervisor) -> Result<Slot, ErrorInfo> {
    let id = sup.new_job_id();
    let dir = sup.job_dir(&id)?;
    let worktree = sup.worktree_dir(&id);
    Ok(Slot { id, dir, worktree })
}

async fn prepare(
    workspace: &Path,
    target: Target,
    slot: &Slot,
    max_diff_bytes: u64,
) -> Result<Prepared, ErrorInfo> {
    let (ws, dir, wt) = (
        workspace.to_path_buf(),
        slot.dir.clone(),
        slot.worktree.clone(),
    );
    let result =
        tokio::task::spawn_blocking(move || git::prepare(&ws, &target, &dir, &wt, max_diff_bytes))
            .await
            .map_err(|e| ErrorInfo::new(ErrorCode::Internal, format!("snapshot task failed: {e}")))
            .and_then(|r| r);
    if result.is_err() {
        // No job was recorded, so its directory is not needed.
        let _ = std::fs::remove_dir_all(&slot.dir);
    }
    result
}

struct Run {
    kind: &'static str,
    /// How the backend was chosen, recorded in `resolved`.
    chosen: crate::serve::Chosen,
    backend: BackendKind,
    program: PathBuf,
    /// Where the job is recorded as running: the caller's workspace.
    workspace: PathBuf,
    /// Where the backend runs: the snapshot worktree, or the workspace.
    cwd: PathBuf,
    prompt: String,
    slot: Slot,
    with_assumptions: bool,
    max_findings: Option<usize>,
    extra: Map<String, Value>,
    /// The worktree to remove when the job ends.
    cleanup: Option<(PathBuf, PathBuf)>,
    /// Run `codex exec review` on this target instead of the prompt.
    native: Option<NativeTarget>,
    /// Warnings to return with the result.
    warnings: Vec<String>,
    /// Keep the backend session so `continue_from` can resume it.
    persist_session: bool,
    /// The backend session to resume.
    resume: Option<String>,
    /// Files and directories outside `cwd` the backend may read: the paths
    /// a challenge names.
    read_paths: Vec<PathBuf>,
}

/// A prepared snapshot and job directory no job owns yet, removed on drop
/// unless disarmed.
struct Unowned {
    worktree: Option<(PathBuf, PathBuf)>,
    dir: Option<PathBuf>,
}

impl Unowned {
    fn disarm(mut self) {
        self.worktree = None;
        self.dir = None;
    }
}

impl Drop for Unowned {
    fn drop(&mut self) {
        if let Some((root, wt)) = self.worktree.take() {
            git::remove_worktree(&root, &wt);
        }
        if let Some(dir) = self.dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

async fn start(app: &App, ctx: &Context, common: Common, run: Run) -> Result<Envelope, ErrorInfo> {
    let sup = app.supervisor()?;
    let Run {
        kind,
        chosen,
        backend,
        program,
        workspace,
        cwd,
        prompt,
        slot,
        with_assumptions,
        max_findings,
        extra,
        cleanup,
        native,
        warnings,
        persist_session,
        resume,
        read_paths,
    } = run;
    // A review reads a snapshot, so it may run git reads in it (issue 153).
    // A challenge reads repository content too, from a snapshot or the
    // workspace, so its reads are served the same way (#374).
    let served = (kind == "review" && cleanup.is_some()) || kind == "challenge";
    let git_reads = match served.then(std::env::current_exe).transpose() {
        Ok(program) => program.map(|program| GitReads {
            program,
            // The diff, which the prompt names (written by `git::prepare`
            // into the job directory), or the paths a challenge names.
            files: if cleanup.is_some() {
                vec![slot.dir.join("diff.patch")]
            } else {
                read_paths
            },
            git_dir: git::common_dir(&cwd).filter(|d| !d.starts_with(&cwd)),
        }),
        // Without it a Claude review or challenge would fall back to the
        // built-in file tools, which read anything (#363, #374).
        Err(e) if backend == BackendKind::Claude => {
            if let Some((root, wt)) = &cleanup {
                git::remove_worktree(root, wt);
            }
            let _ = std::fs::remove_dir_all(&slot.dir);
            return Err(ErrorInfo::new(
                ErrorCode::Internal,
                format!("could not find the secondo binary to serve the job's reads: {e}"),
            ));
        }
        Err(_) => None,
    };
    let checked = app
        .config(&workspace)
        .and_then(|config| check_sandbox(&config, common.sandbox, cleanup.is_some()));
    let inherit_sandbox = match checked {
        Ok(inherit) => inherit,
        Err(e) => {
            // Refused before any job was recorded: drop what was prepared.
            if let Some((root, wt)) = &cleanup {
                git::remove_worktree(root, wt);
            }
            let _ = std::fs::remove_dir_all(&slot.dir);
            return Err(e);
        }
    };
    // A Codex job is confined only on a version known to support it.
    // The snapshot and job directory exist but no job owns them yet: if the
    // server stops during the probe, the guard removes them.
    let cli_version = if backend == BackendKind::Codex && !inherit_sandbox {
        let guard = Unowned {
            worktree: cleanup.clone(),
            dir: Some(slot.dir.clone()),
        };
        let version = secondo_backends::read_version(backend, &program).await.ok();
        guard.disarm();
        version
    } else {
        None
    };
    // Findings dismissed earlier in this repository are not raised again.
    let dismissals = crate::dismiss::lookup(app, &workspace);
    let on_finish = cleanup.map(|(root, wt)| {
        Box::new(move || git::remove_worktree(&root, &wt)) as secondo_core::OnFinish
    });
    let job = if let Some(target) = native {
        let req = NativeReviewRequest {
            program,
            worktree: cwd,
            target,
            model: common.model,
            effort: common.effort,
            profile: common.profile,
            codex_home: app.probe.codex_home.clone(),
            max_findings,
            extra,
            dismissals,
            warnings,
            extra_args: common.extra_args.clone().unwrap_or_default(),
            inherit_sandbox,
            cli_version,
        };
        match native_review_job(backend, req) {
            Some(job) => job,
            None => {
                if let Some(f) = on_finish {
                    f();
                }
                let _ = std::fs::remove_dir_all(&slot.dir);
                return Err(ErrorInfo::new(
                    ErrorCode::InvalidArgument,
                    format!("`{}` has no built-in reviewer", backend.program()),
                ));
            }
        }
    } else {
        ask_job(AskRequest {
            git_reads,
            protect: Vec::new(),
            write_root: None,
            tmp_dir: None,
            backend,
            program,
            workspace: cwd.clone(),
            prompt,
            model: common.model,
            effort: common.effort,
            profile: common.profile,
            codex_home: app.probe.codex_home.clone(),
            cli_version,
            structured: Some(Structured {
                schema: findings::schema(with_assumptions),
                schema_file: slot.dir.join("schema.json"),
                read_dir: Some(slot.dir.clone()),
                max_findings,
                extra,
                check_root: Some(cwd.clone()),
                dismissals,
            }),
            persist_session,
            resume,
            warnings,
            extra_args: common.extra_args.clone().unwrap_or_default(),
            inherit_sandbox,
            write: Default::default(),
        })
    };
    let timeout = Duration::from_secs(
        common
            .timeout_seconds
            .unwrap_or(DEFAULT_TIMEOUT_SECONDS)
            .max(1),
    );
    let info = sup
        .start_waiting(
            JobRequest {
                id: Some(slot.id.clone()),
                kind: kind.to_string(),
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
                on_finish,
                host_session: crate::serve::host_session(ctx),
                after_run: None,
            },
            slot_wait(common.wait_for_slot_seconds),
            &|| !ctx.is_cancelled(),
        )
        .await;
    let info = match info {
        Ok(info) => info,
        Err(e) => {
            // The supervisor removed the worktree; a refused job has no row,
            // so nothing refers to its directory either.
            if sup.record(&slot.id).is_err() {
                let _ = std::fs::remove_dir_all(&slot.dir);
            }
            return Err(e);
        }
    };
    sup.wait(
        &info.id,
        wait_duration(common.wait_seconds),
        progress_reporter(ctx),
    )
    .await
}

/// How long naming a working-tree target may take before the review goes
/// on without one.
const TREE_STATE_LIMIT: Duration = Duration::from_secs(10);

/// Run `work` on a thread of its own for at most [`TREE_STATE_LIMIT`].
/// Not a blocking task of the runtime, which waits for those when it
/// shuts down: this reads the caller's files, and is left behind if it
/// does not come back.
async fn bounded<T: Send + 'static>(
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    let (done, result) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("secondo-tree-state".into())
        .spawn(move || {
            let _ = done.send(work());
        })
        .ok()?;
    tokio::time::timeout(TREE_STATE_LIMIT, result)
        .await
        .ok()?
        .ok()?
}

fn coverage_extra(target: &Target, prepared: &Prepared) -> Map<String, Value> {
    let mut extra = Map::new();
    extra.insert("target".into(), json!(target.describe()));
    extra.insert("snapshot".into(), json!(prepared.snapshot));
    extra.insert(
        "coverage".into(),
        serde_json::to_value(&prepared.coverage).unwrap_or(Value::Null),
    );
    extra
}

/// Remove a worktree if a step after `prepare` fails before the job owns it.
fn discard(prepared: &Prepared) {
    git::remove_worktree(&prepared.repo_root, &prepared.worktree);
}

/// The backend for a native review when the call names none.
const NATIVE_DEFAULT: BackendKind = BackendKind::Codex;

pub(crate) async fn review(app: &App, ctx: &Context, input: ReviewInput) -> Envelope {
    match start_review(app, ctx, input).await {
        Ok(e) => e,
        Err(e) => Envelope::error(e),
    }
}

async fn start_review(
    app: &App,
    ctx: &Context,
    mut input: ReviewInput,
) -> Result<Envelope, ErrorInfo> {
    refuse_unknown(
        &input.common.unknown,
        "",
        crate::serve::workspace_hint(&input.common.unknown),
    )?;
    refuse_inside_job(app)?;
    if input.common.continue_from.is_some() {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "reviews keep no backend session, so `continue_from` does not apply; to discuss a review, call secondo_ask with `from_job`",
        ));
    }
    let sup = Arc::clone(app.supervisor()?);
    let workspace = resolve_workspace(input.common.workspace.as_deref(), &app.default_workspace)?;
    let config = app.config(&workspace)?;
    let host = ctx.client_info().map(|i| i.name);
    // The backend that would run without `native`: the call's, the
    // config's, or the one the host default picks among those installed
    // (the provider that is not the host, else the host's own).
    // A configured backend that does not fit `mode` gives way to it, so it
    // neither runs nor turns on `native` from config.
    let mode = input.common.mode.unwrap_or_default();
    let configured = input.common.backend.or(config
        .backend(Verb::Review)
        .filter(|b| crate::serve::fits(mode, host.as_deref(), *b)));
    // When nothing allowed can run, report that, not a native refusal;
    // an explicit `native: true` is checked on its own below.
    let would_run = match configured {
        Some(b) => b,
        None => match choose_backend(
            None,
            input.common.mode.unwrap_or_default(),
            Verb::Review,
            host.as_deref(),
            &app.probe,
            &config,
        )
        .await
        {
            Ok(c) => c.kind,
            Err(e) if input.native != Some(true) => return Err(e),
            Err(_) => NATIVE_DEFAULT,
        },
    };
    let has_native = |b: BackendKind| secondo_backends::backend(b).capabilities().native_review;
    // `native` from config applies only where a backend with a built-in
    // reviewer would run anyway.
    let native = input
        .native
        .unwrap_or_else(|| config.native() && has_native(would_run));
    let (extra_context, warnings) = if native {
        (None, Vec::new())
    } else {
        let packed = crate::context::pack(
            &sup,
            &workspace,
            input.common.context_paths.as_deref(),
            input.common.from_job.as_deref(),
        )
        .await?;
        (
            packed.with_context(input.common.context.as_deref()),
            packed.warnings,
        )
    };
    // A backend with no built-in reviewer gives way to Codex when the call
    // asks for `native`; say so.
    let mut switched = None;
    let wanted = if native {
        match input.common.backend {
            None => {
                if !has_native(would_run) {
                    let which = if configured.is_some() {
                        "configured"
                    } else {
                        "default"
                    };
                    switched = Some(format!(
                        "native review runs on {}; the {which} backend {} was not used",
                        NATIVE_DEFAULT.program(),
                        would_run.program()
                    ));
                }
                Some((NATIVE_DEFAULT, Source::Native))
            }
            // With `native` passed too, leaving out `backend` alone would
            // not help: `native` picks Codex again. `native` from config
            // gives way to the call's `backend` on its own.
            Some(b) if secondo_backends::backend(b).capabilities().native_review => {
                let source = if input.native == Some(true) {
                    Source::Native
                } else {
                    Source::Call
                };
                Some((b, source))
            }
            Some(other) => {
                return Err(ErrorInfo::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "`native` is Codex's built-in reviewer; it does not apply to `{}`",
                        other.program()
                    ),
                ));
            }
        }
    } else {
        requested(None, input.common.backend, config.backend(Verb::Review))
    };
    let chosen = choose_backend(
        wanted,
        input.common.mode.unwrap_or_default(),
        Verb::Review,
        host.as_deref(),
        &app.probe,
        &config,
    )
    .await?;
    let (backend, program) = (chosen.kind, chosen.path.clone());
    input.common.apply(&config, Verb::Review, backend)?;
    let target = target_from(input.target, input.base, input.commit)?;
    // What a hook would ask a review of, taken before the snapshot: an
    // edit made from here on changes the tree but not this, so the tree
    // the hook sees later is never taken for the one reviewed (#592).
    // A review told what to look at is not a review of the whole target.
    let tree_before = if target == Target::WorkingTree && input.focus.is_none() {
        let ws = workspace.clone();
        bounded(move || crate::hook::working_tree_state(&ws).map(|state| state.target)).await
    } else {
        None
    };
    let slot = slot(&sup)?;
    let prepared = prepare(
        &workspace,
        target.clone(),
        &slot,
        input
            .max_diff_bytes
            .unwrap_or(DEFAULT_MAX_DIFF_BYTES)
            .max(1),
    )
    .await?;
    // Codex's read-only sandbox lets it run commands without writing;
    // Claude Code is told about its git reads in its own note.
    let mut prompt = findings::review_prompt(
        backend == BackendKind::Codex,
        &target.describe(),
        &prepared.diff_path.display().to_string(),
        &prepared.coverage.readable_files(),
        &prepared.coverage.skipped_files(),
        prepared.coverage.truncated,
        input.focus.as_deref(),
        extra_context.as_deref(),
    );
    // So the reviewer can tag a repeat however it words it (#366).
    findings::push_dismissals(
        &mut prompt,
        &crate::dismiss::lookup(app, &workspace),
        &prepared
            .coverage
            .files_reviewed
            .iter()
            .chain(prepared.coverage.files_skipped.iter().map(|s| &s.path))
            .cloned()
            .collect::<Vec<_>>(),
    );
    let mut run = Run {
        kind: "review",
        chosen,
        backend,
        program,
        workspace,
        cwd: prepared.worktree.clone(),
        prompt,
        slot,
        with_assumptions: false,
        max_findings: input.max_findings.or(config.max_findings(Verb::Review)),
        extra: coverage_extra(&target, &prepared),
        cleanup: Some((prepared.repo_root.clone(), prepared.worktree.clone())),
        warnings,
        persist_session: false,
        resume: None,
        read_paths: Vec::new(),
        native: native.then(|| match target {
            Target::Branch { .. } => NativeTarget::Base(prepared.base.clone()),
            _ => NativeTarget::Commit(prepared.snapshot.clone()),
        }),
    };
    // A diff that was cut, or that left files out, did not cover the
    // target, and neither did a review told what to look at. No hook asks
    // for a review of staged changes alone. When in doubt nothing is
    // named: the cost is one more request.
    let partial = prepared.coverage.truncated
        || !prepared.coverage.files_skipped.is_empty()
        || input.focus.is_some();
    let covers = match &target {
        _ if partial => None,
        // The tree as it is now, when it is as it was before the snapshot
        // and the snapshot holds exactly it. The snapshot itself is
        // compared: the tree can change and change back around it.
        Target::WorkingTree => match tree_before {
            Some(before) => {
                let (ws, wt) = (run.workspace.clone(), prepared.worktree.clone());
                let (base, snapshot) = (prepared.base.clone(), prepared.snapshot.clone());
                bounded(move || {
                    let now = crate::hook::working_tree_state(&ws)?;
                    (now.target == before && now.is_snapshot(&wt, &base, &snapshot))
                        .then_some(now.target)
                })
                .await
            }
            None => None,
        },
        Target::Staged => None,
        Target::Branch { .. } => Some(crate::hook::branch_target(
            &prepared.snapshot,
            &prepared.base,
        )),
        Target::Commit { .. } => Some(crate::hook::commit_target(&prepared.snapshot)),
    };
    if let Some(covers) = covers {
        run.extra.insert(crate::hook::COVERS.into(), json!(covers));
    }
    if native {
        run.extra
            .insert("reviewer".into(), json!("codex exec review"));
    }
    run.warnings.extend(switched);
    if native
        && (input
            .common
            .context
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
            || input
                .common
                .context_paths
                .as_ref()
                .is_some_and(|paths| !paths.is_empty())
            || input.common.from_job.is_some())
    {
        run.warnings.push(
            "`context`, `context_paths` and `from_job` were not passed: codex exec review takes no instructions together with a commit or base"
                .to_string(),
        );
    }
    if native && input.focus.as_deref().is_some_and(|f| !f.trim().is_empty()) {
        run.warnings.push(
            "`focus` was not passed: codex exec review takes no instructions together with a commit or base"
                .to_string(),
        );
    }
    let result = start(app, ctx, input.common, run).await;
    if result.is_err() && prepared.worktree.exists() {
        discard(&prepared);
    }
    result
}

pub(crate) async fn challenge(app: &App, ctx: &Context, input: ChallengeInput) -> Envelope {
    match start_challenge(app, ctx, input).await {
        Ok(e) => e,
        Err(e) => Envelope::error(e),
    }
}

async fn start_challenge(
    app: &App,
    ctx: &Context,
    mut input: ChallengeInput,
) -> Result<Envelope, ErrorInfo> {
    const INSIDE: &str = "; `text`, `paths`, `target`, `base` and `commit` go inside `subject`";
    let misplaced = ["text", "paths", "path", "target", "base", "commit"]
        .iter()
        .any(|k| input.common.unknown.contains_key(*k));
    let hint = format!(
        "{}{}",
        if misplaced { INSIDE } else { "" },
        crate::serve::workspace_hint(&input.common.unknown)
    );
    let mut names = unknown_names(&input.common.unknown, "");
    if let Some(subject) = &input.subject {
        names.extend(unknown_names(&subject.unknown, "subject."));
    }
    refuse_unknown_names(names, &hint)?;
    let Some(subject) = input.subject.take() else {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`subject` is required: give `text`, `paths` or `target` inside it",
        ));
    };
    refuse_inside_job(app)?;
    let sup = Arc::clone(app.supervisor()?);
    let resume = match input.common.continue_from.as_deref() {
        Some(_) if subject.target.is_some() => {
            return Err(ErrorInfo::new(
                ErrorCode::InvalidArgument,
                "a challenge of git changes runs in a temporary snapshot, so `continue_from` does not apply; give the subject as text or paths",
            ));
        }
        Some(c) => Some(crate::context::resolve_continue(
            &sup,
            c,
            input.common.backend,
            "secondo_challenge",
        )?),
        None => None,
    };
    let requested_workspace = input.common.workspace.clone().or_else(|| {
        resume
            .as_ref()
            .and_then(|r| r.workspace.as_ref())
            .map(|w| w.display().to_string())
    });
    let workspace = resolve_workspace(requested_workspace.as_deref(), &app.default_workspace)?;
    let given = [
        subject.text.is_some(),
        subject.paths.is_some(),
        subject.target.is_some(),
    ]
    .iter()
    .filter(|b| **b)
    .count();
    if given != 1 {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`subject` needs exactly one of `text`, `paths` or `target`",
        ));
    }
    // Blank values are ignored, as `target_from` ignores them.
    let set = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
    if subject.target.is_none() && (set(&subject.base) || set(&subject.commit)) {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`subject.base` and `subject.commit` apply only with `subject.target`",
        ));
    }
    let config = app.config(&workspace)?;
    let host = ctx.client_info().map(|i| i.name);
    let chosen = choose_backend(
        requested(
            resume.as_ref().map(|r| r.backend),
            input.common.backend,
            config.backend(Verb::Challenge),
        ),
        input.common.mode.unwrap_or_default(),
        Verb::Challenge,
        host.as_deref(),
        &app.probe,
        &config,
    )
    .await?;
    let (backend, program) = (chosen.kind, chosen.path.clone());
    input.common.apply(&config, Verb::Challenge, backend)?;
    let packed = crate::context::pack(
        &sup,
        &workspace,
        input.common.context_paths.as_deref(),
        input.common.from_job.as_deref(),
    )
    .await?;
    let extra_context = packed.with_context(input.common.context.as_deref());
    let context = extra_context.as_deref();
    let slot = slot(&sup)?;
    let focus = input.focus.as_deref();

    let mut run = Run {
        kind: "challenge",
        chosen,
        backend,
        program,
        workspace: workspace.clone(),
        cwd: workspace.clone(),
        prompt: String::new(),
        slot,
        with_assumptions: true,
        max_findings: input.max_findings.or(config.max_findings(Verb::Challenge)),
        extra: Map::new(),
        cleanup: None,
        native: None,
        warnings: packed.warnings.clone(),
        // Challenges of text or files keep their session for continue_from.
        persist_session: subject.target.is_none(),
        resume: resume.map(|r| r.session),
        read_paths: Vec::new(),
    };

    let mut prepared = None;
    if let Some(text) = &subject.text {
        if text.trim().is_empty() {
            return Err(ErrorInfo::new(
                ErrorCode::InvalidArgument,
                "`subject.text` is empty",
            ));
        }
        run.prompt = findings::challenge_prompt(&Subject::Text(text), context, focus);
    } else if let Some(paths) = &subject.paths {
        let paths = check_paths(&workspace, paths)?;
        run.read_paths = paths.iter().map(|p| workspace.join(p)).collect();
        run.prompt = findings::challenge_prompt(&Subject::Paths(&paths), context, focus);
        run.extra.insert("paths".into(), json!(paths));
    } else {
        let target = target_from(subject.target, subject.base, subject.commit)?;
        let p = prepare(
            &workspace,
            target.clone(),
            &run.slot,
            DEFAULT_MAX_DIFF_BYTES,
        )
        .await?;
        let diff = p.diff_path.display().to_string();
        run.prompt = findings::challenge_prompt(
            &Subject::Diff {
                target: &target.describe(),
                diff_path: &diff,
                files: &p.coverage.readable_files(),
                skipped: &p.coverage.skipped_files(),
                truncated: p.coverage.truncated,
            },
            context,
            focus,
        );
        run.extra = coverage_extra(&target, &p);
        run.cwd = p.worktree.clone();
        run.cleanup = Some((p.repo_root.clone(), p.worktree.clone()));
        prepared = Some(p);
    }

    let result = start(app, ctx, input.common, run).await;
    if result.is_err()
        && let Some(p) = &prepared
        && p.worktree.exists()
    {
        discard(p);
    }
    result
}

/// Whether a directory holds a readable file at any depth: a regular
/// file, or a symlink to one. Gives up, answering yes, after a few
/// thousand entries, so a large tree costs little. Symlinked directories
/// are not followed. An error when the top directory cannot be read.
fn dir_has_file(dir: &Path) -> std::io::Result<bool> {
    let mut queue = vec![dir.to_path_buf()];
    let mut seen = 0;
    let mut top = true;
    while let Some(d) = queue.pop() {
        let entries = match std::fs::read_dir(&d) {
            Ok(e) => e,
            Err(e) if top => return Err(e),
            Err(_) => continue,
        };
        top = false;
        for entry in entries.flatten() {
            seen += 1;
            if seen > 5000 {
                return Ok(true);
            }
            match entry.file_type() {
                Ok(t) if t.is_dir() => queue.push(entry.path()),
                Ok(t) if t.is_file() => return Ok(true),
                // A symlink counts when it leads to a file.
                Ok(t) if t.is_symlink() && entry.path().is_file() => return Ok(true),
                _ => {}
            }
        }
    }
    Ok(false)
}

/// Paths must exist, and a directory must hold a file. Relative paths are
/// relative to the workspace.
fn check_paths(workspace: &Path, paths: &[String]) -> Result<Vec<String>, ErrorInfo> {
    if paths.is_empty() {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`subject.paths` is empty",
        ));
    }
    let mut missing = Vec::new();
    let mut empty = Vec::new();
    for p in paths {
        let full = if Path::new(p).is_absolute() {
            PathBuf::from(p)
        } else {
            workspace.join(p)
        };
        if !full.exists() {
            missing.push(p.clone());
        } else if full.is_dir() {
            match dir_has_file(&full) {
                Ok(true) => {}
                Ok(false) => empty.push(format!("{p} is a directory with no files to read")),
                Err(e) => empty.push(format!("{p} could not be read: {e}")),
            }
        }
    }
    let mut problems = Vec::new();
    if !missing.is_empty() {
        problems.push(format!(
            "not found in {}: {}",
            workspace.display(),
            missing.join(", ")
        ));
    }
    if !empty.is_empty() {
        problems.push(format!("`subject.paths`: {}", empty.join("; ")));
    }
    if problems.is_empty() {
        Ok(paths.to_vec())
    } else {
        Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            problems.join("; "),
        ))
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;

    #[test]
    fn a_path_that_is_an_empty_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("empty/nested")).unwrap();
        std::fs::create_dir_all(dir.path().join("full/nested")).unwrap();
        std::fs::write(dir.path().join("full/nested/a.rs"), "x").unwrap();
        let err = check_paths(dir.path(), &["empty".into()]).unwrap_err();
        assert!(
            err.message.contains("empty is a directory with no files"),
            "{}",
            err.message
        );
        assert!(check_paths(dir.path(), &["full".into()]).is_ok());
        assert!(check_paths(dir.path(), &["full/nested/a.rs".into()]).is_ok());
        // Both problems at once.
        let err = check_paths(dir.path(), &["gone.rs".into(), "empty".into()]).unwrap_err();
        assert!(
            err.message.contains("not found")
                && err.message.contains("gone.rs")
                && err.message.contains("empty is a directory"),
            "{}",
            err.message
        );
        #[cfg(unix)]
        {
            // A dangling link is not a file to read; a link to a file is.
            let links = dir.path().join("links");
            std::fs::create_dir(&links).unwrap();
            std::os::unix::fs::symlink(dir.path().join("nowhere"), links.join("dead")).unwrap();
            assert!(check_paths(dir.path(), &["links".into()]).is_err());
            std::os::unix::fs::symlink(dir.path().join("full/nested/a.rs"), links.join("ok"))
                .unwrap();
            assert!(check_paths(dir.path(), &["links".into()]).is_ok());
        }
    }

    #[test]
    fn base_and_commit_need_their_target() {
        let s = |v: &str| Some(v.to_string());
        let err = target_from(None, s("main"), None).unwrap_err();
        assert!(err.message.contains("`target: branch`"), "{}", err.message);
        let err = target_from(Some(TargetKind::Staged), None, s("abc")).unwrap_err();
        assert!(err.message.contains("`target: commit`"), "{}", err.message);
        let err = target_from(Some(TargetKind::Commit), s("main"), None).unwrap_err();
        assert!(err.message.contains("`base`"), "{}", err.message);
        assert!(matches!(
            target_from(Some(TargetKind::Branch), s("main"), None),
            Ok(Target::Branch { .. })
        ));
        assert!(matches!(
            target_from(Some(TargetKind::Commit), None, s("abc")),
            Ok(Target::Commit { .. })
        ));
        // Blank values are ignored, as before.
        assert!(matches!(
            target_from(None, s(" "), s("")),
            Ok(Target::WorkingTree)
        ));
    }
}
