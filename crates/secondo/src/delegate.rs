//! `secondo_delegate`: the other agent does a task in a temporary git
//! worktree. Its work is committed to a branch and returned as a diff;
//! nothing is applied to the caller's tree.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use schemars::JsonSchema;
use secondo_backends::BackendKind;
use secondo_backends::ask::{AskRequest, Write, ask_job};
use secondo_core::git::{self, DelegateStart};
use secondo_core::supervisor::CASE_ONLY_PATCH_WARNING;
use secondo_core::{Collected, Envelope, ErrorCode, ErrorInfo, JobRequest};
use serde::Deserialize;
use serde_json::{Value, json};
use tower_mcp::extract::Context;

use crate::config::{Config, Verb};
use crate::serve::{
    App, DEFAULT_TIMEOUT_SECONDS, SandboxMode, Unknown, check_extra_args, choose_backend,
    progress_reporter, refuse_inside_job, refuse_unknown, requested, resolve_workspace, slot_wait,
    wait_duration,
};

/// Arguments of `secondo_delegate`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub struct DelegateInput {
    /// The task, such as "add a test for the empty input case".
    pub task: String,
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
    /// Absolute path of the repository. Defaults to the server's working
    /// directory.
    #[serde(default)]
    pub workspace: Option<String>,
    /// The commit to start from. Defaults to `HEAD`, plus uncommitted
    /// changes when `include_uncommitted` is on.
    #[serde(default)]
    pub base: Option<String>,
    /// Start from your uncommitted changes and untracked files too (default
    /// true). Ignored when `base` is given.
    #[serde(default)]
    pub include_uncommitted: Option<bool>,
    /// Extra text for the backend, such as constraints or how to test.
    #[serde(default)]
    pub context: Option<String>,
    /// Files packed into the prompt, relative to the workspace or absolute.
    #[serde(default)]
    pub context_paths: Option<Vec<String>>,
    /// A finished job whose result is added to the prompt, such as a review
    /// whose findings to fix.
    #[serde(default)]
    pub from_job: Option<String>,
    /// `workspace_write` (default): writes only in the worktree. `inherit`:
    /// the CLI's own config decides. `full`: no sandbox, and only with
    /// `allow_full_access = true` in the user config.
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
    /// Extra CLI arguments, appended as given. Refused unless the user
    /// config sets `allow_extra_args = true`.
    #[serde(default)]
    pub extra_args: Option<Vec<String>>,
    /// Ignored paths the task needs, such as `.env` or `node_modules`,
    /// relative to the workspace: copied into the worktree before the
    /// backend starts, added to `[delegate] worktree_copy`.
    #[serde(default)]
    pub worktree_copy: Option<Vec<String>>,
    /// An earlier delegate job (`j-...`) to continue: its backend session
    /// is resumed in a worktree that starts from its result, and the new
    /// work lands on a new branch on top of it. Takes the backend and
    /// workspace from that job.
    #[serde(default)]
    pub continue_from: Option<String>,
    /// Arguments this tool does not have; refused before anything runs.
    #[serde(flatten)]
    #[schemars(skip)]
    pub unknown: Unknown,
}

pub(crate) async fn delegate(app: &App, ctx: &Context, input: DelegateInput) -> Envelope {
    match start(app, ctx, input).await {
        Ok(e) => e,
        Err(e) => Envelope::error(e),
    }
}

/// The write mode for a delegate job, and whether the CLI's own sandbox
/// applies instead.
fn write_mode(config: &Config, requested: Option<SandboxMode>) -> Result<(Write, bool), ErrorInfo> {
    match requested.unwrap_or(SandboxMode::WorkspaceWrite) {
        SandboxMode::WorkspaceWrite => Ok((Write::Workspace, false)),
        SandboxMode::Inherit => Ok((Write::None, true)),
        SandboxMode::Full if config.allow_full_access() => Ok((Write::Full, false)),
        SandboxMode::Full => Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "sandbox `full` is off, and only the user turns it on: ask the user to set \
             `allow_full_access = true` at the top level of the user config file. secondo_config \
             does not set it",
        )),
        SandboxMode::ReadOnly => Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "a delegate job writes; for a read-only answer call secondo_ask",
        )),
    }
}

/// The chain a continued job belongs to, for its result.
#[derive(Clone, serde::Serialize, Deserialize)]
struct Origin {
    job_id: String,
    chain_root: String,
    base: String,
    includes_uncommitted: bool,
    /// The job that supplied the changes this continuation started from.
    #[serde(default)]
    take_job: Option<String>,
}

/// Where a continued delegate job starts.
struct Continuation {
    job_id: String,
    /// The first job of the chain: every job of it works at its worktree
    /// path, where Claude Code finds the session.
    chain_root: String,
    backend: BackendKind,
    session: String,
    workspace: std::path::PathBuf,
    /// The commit the new worktree starts from: the earlier job's result.
    commit: String,
    /// The earlier job's own start, for `take`.
    origin_base: String,
    origin_includes_uncommitted: bool,
    origin_take_job: Option<String>,
    /// The `worktree_copy` paths the earlier job asked for, copied again.
    worktree_copy: Vec<String>,
}

async fn continuation(
    sup: &secondo_core::Supervisor,
    input: &DelegateInput,
    continue_from: &str,
) -> Result<Continuation, ErrorInfo> {
    let invalid = |m: String| ErrorInfo::new(ErrorCode::InvalidArgument, m);
    let id = continue_from.trim();
    if !id.starts_with("j-") {
        return Err(invalid(
            "`continue_from` on secondo_delegate takes a delegate job ID (j-...)".to_string(),
        ));
    }
    if input.base.is_some() || input.include_uncommitted.is_some() {
        return Err(invalid(
            "`base` and `include_uncommitted` do not apply with `continue_from`: the job starts \
             from the earlier job's result"
                .to_string(),
        ));
    }
    let resume = crate::context::resolve_continue(sup, id, input.backend, "secondo_delegate")?;
    if let Some(mut latest) = sup.continued_by(id) {
        let mut seen = HashSet::from([id.to_string(), latest.clone()]);
        while let Some(next) = sup.continued_by(&latest) {
            if !seen.insert(next.clone()) {
                return Err(invalid(format!(
                    "job {id} cannot be continued because its continuation chain contains a cycle"
                )));
            }
            latest = next;
        }
        return Err(invalid(format!(
            "job {id} was already continued. Continue {latest}, which holds the latest session in the chain"
        ))
        .next_step(secondo_core::NextStep::tool(
            "secondo_delegate",
            json!({"continue_from": latest}),
        )));
    }
    let record = sup.record(id)?;
    if record.info.kind != "delegate" {
        return Err(invalid(format!(
            "job {id} is a {} job; `continue_from` here takes a delegate job (for others use \
             `from_job`)",
            record.info.kind
        )));
    }
    let result = record
        .envelope
        .as_ref()
        .and_then(|e| e.result.as_ref())
        .cloned()
        .unwrap_or_default();
    let commit = result["commit"]
        .as_str()
        .or(result["base"].as_str())
        .ok_or_else(|| invalid(format!("job {id} left no commit to continue from")))?
        .to_string();
    let workspace = resume
        .workspace
        .unwrap_or_else(|| std::path::PathBuf::from(&record.info.workspace));
    if let Some(given) = input.workspace.as_deref() {
        let same = std::fs::canonicalize(given).ok() == std::fs::canonicalize(&workspace).ok();
        if !same {
            return Err(invalid(format!(
                "job {id} ran in {}; leave `workspace` out to continue it",
                workspace.display()
            )));
        }
    }
    // The recorded result commit must still be available in the repository.
    secondo_core::git::repo_root(&workspace)?;
    if secondo_core::git::resolve_commit(&workspace, &commit).is_none() {
        let short = commit.get(..12).unwrap_or(&commit);
        let collected_commit = result["commit"].is_string();
        let why = if collected_commit {
            format!("its result (commit {short}) is no longer in the repository")
        } else {
            format!(
                "it made no changes, and the commit it started from ({short}) is no longer in the repository"
            )
        };
        let message = format!("job {id} cannot be continued: {why}");
        if collected_commit
            && let Some(envelope) = record.envelope
            && sup
                .with_current_take(envelope)
                .await
                .result
                .is_some_and(|result| result["take_uses_saved_patch"].as_bool() == Some(true))
        {
            return Err(invalid(format!(
                "{message}. Retrieve the saved patch before starting a fresh delegate job"
            ))
            .next_step(secondo_core::NextStep::tool(
                "secondo_job_result",
                json!({"job_id": id}),
            )));
        }
        return Err(
            invalid(format!("{message}. Start a fresh delegate job")).next_step(
                secondo_core::NextStep::tool(
                    "secondo_delegate",
                    json!({
                        "continue_from": null,
                        "workspace": workspace.display().to_string(),
                        "backend": record.info.backend,
                    }),
                ),
            ),
        );
    }
    // A job that continued another carries the chain's start.
    let origin_base = result["chain_base"]
        .as_str()
        .or(result["base"].as_str())
        .unwrap_or(&commit)
        .to_string();
    let origin_includes_uncommitted = result["chain_includes_uncommitted"]
        .as_bool()
        .or(result["includes_uncommitted"].as_bool())
        .unwrap_or(false);
    let chain_root = result["chain_root"].as_str().unwrap_or(id).to_string();
    let worktree_copy = result["worktree_copy"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str().map(str::to_string))
        .collect();
    let origin_take_job = earlier_take_job(sup, id.to_string(), &commit, result);
    Ok(Continuation {
        job_id: id.to_string(),
        chain_root,
        backend: resume.backend,
        session: resume.session,
        workspace,
        origin_base,
        origin_includes_uncommitted,
        origin_take_job,
        commit,
        worktree_copy,
    })
}

/// Skip verification-only jobs to find the saved handoff for this starting
/// commit. The earlier result can offer its current instructions after cleanup.
fn earlier_take_job(
    sup: &secondo_core::Supervisor,
    mut job_id: String,
    commit: &str,
    mut result: Value,
) -> Option<String> {
    let mut seen = HashSet::new();
    while seen.insert(job_id.clone()) {
        if result["commit"].as_str() == Some(commit)
            && result["take"]
                .as_array()
                .is_some_and(|commands| !commands.is_empty())
        {
            return Some(job_id);
        }
        // A job with a collected branch can deliberately have no take
        // instructions, for example when it undid the entire chain.
        if result["commit"].is_string() || result["branch"].is_string() {
            return None;
        }
        job_id = result["continued_from"].as_str()?.to_string();
        let record = sup.record(&job_id).ok()?;
        if record.info.kind != "delegate" || !record.info.state.is_terminal() {
            return None;
        }
        result = record.envelope?.result?;
    }
    None
}

/// The prompt for a continuation, which runs at `dir`: the chain's first
/// worktree path, which the earlier job's ID does not name.
fn continue_prompt(
    dir: &Path,
    task: &str,
    context: Option<&str>,
    copied: &[std::path::PathBuf],
) -> String {
    let mut ignored = String::from("Ignored files you made earlier are not here.");
    if !copied.is_empty() {
        let list: Vec<String> = copied.iter().map(|p| p.display().to_string()).collect();
        ignored.push_str(&format!(
            " These ignored paths, relative to the repository root, were copied in from the \
             workspace: {}.",
            list.join(", ")
        ));
    }
    // Named as resolved, as the backend reports its working directory:
    // Claude Code's edit permission covers only that spelling, so a path
    // through a symlink (/tmp on macOS) would be refused (#345).
    // Unix only: on Windows it would give a \\?\ path, spelled unlike the
    // working directory the backend is given.
    #[cfg(unix)]
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut p = format!(
        "This continues your earlier work on this task. You are in a fresh temporary git \
         worktree; your working directory is {}, the same path as before, and it holds your \
         earlier changes as committed. {ignored} Make the change described below. Do not \
         commit, push or create branches. End with a short summary of what you changed and \
         what you checked.\n\n\
         ## Task\n\n",
        dir.display()
    );
    p.push_str(task.trim());
    p.push('\n');
    if let Some(c) = context.filter(|c| !c.trim().is_empty()) {
        p.push_str("\n## Context\n\n");
        p.push_str(c.trim());
        p.push('\n');
    }
    p
}

fn prompt(task: &str, context: Option<&str>) -> String {
    let mut p = String::from(
        "You are working in a temporary git worktree made for this task. Make the change \
         described below in this directory. Run the project's tests or checks where that helps. \
         Do not commit, push or create branches: your changes are collected when you finish. \
         End with a short summary of what you changed and what you checked.\n\n## Task\n\n",
    );
    p.push_str(task.trim());
    p.push('\n');
    if let Some(c) = context.filter(|c| !c.trim().is_empty()) {
        p.push_str("\n## Context\n\n");
        p.push_str(c.trim());
        p.push('\n');
    }
    p
}

/// Refuse a sandboxed delegate on a backend older than secondo's minimum,
/// or one whose version cannot be read: an old Claude Code ignores
/// `failIfUnavailable` and runs Bash unsandboxed where the sandbox cannot
/// start.
async fn check_sandbox_version(backend: BackendKind, program: &Path) -> Result<(), ErrorInfo> {
    if backend.minimum_version().is_none() || !backend.sandbox_needs_minimum() {
        return Ok(());
    }
    let version = secondo_backends::read_version(backend, program)
        .await
        .map_err(|e| {
            ErrorInfo::new(
                ErrorCode::SetupError,
                format!("{e}, so secondo cannot check that it sandboxes delegate work"),
            )
        })?;
    match backend.too_old_message(&version) {
        Some(problem) => Err(ErrorInfo::new(ErrorCode::SetupError, problem)),
        None if backend.below_minimum(&version).is_none() => Err(ErrorInfo::new(
            ErrorCode::SetupError,
            format!(
                "could not compare {} version {version:?} with the minimum, so secondo cannot check that it sandboxes delegate work",
                backend.program()
            ),
        )),
        None => Ok(()),
    }
}

async fn start(app: &App, ctx: &Context, input: DelegateInput) -> Result<Envelope, ErrorInfo> {
    refuse_unknown(
        &input.unknown,
        "",
        crate::serve::workspace_hint(&input.unknown),
    )?;
    refuse_inside_job(app)?;
    if input.task.trim().is_empty() {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`task` is empty",
        ));
    }
    let sup = Arc::clone(app.supervisor()?);
    let cont = match input.continue_from.as_deref() {
        Some(c) => Some(continuation(&sup, &input, c).await?),
        None => None,
    };
    let workspace = match &cont {
        Some(c) => c.workspace.clone(),
        None => resolve_workspace(input.workspace.as_deref(), &app.default_workspace)?,
    };
    let config = app.config(&workspace)?;
    let extra_args = check_extra_args(&config, input.extra_args)?;
    let (write, inherit_sandbox) = write_mode(&config, input.sandbox)?;
    let host = ctx.client_info().map(|i| i.name);
    let chosen = choose_backend(
        requested(
            cont.as_ref().map(|c| c.backend),
            input.backend,
            config.backend(Verb::Delegate),
        ),
        input.mode.unwrap_or_default(),
        Verb::Delegate,
        host.as_deref(),
        &app.probe,
        &config,
    )
    .await?;
    let (backend, program) = (chosen.kind, chosen.path.clone());
    if write == Write::Workspace && !inherit_sandbox {
        check_sandbox_version(backend, &program).await?;
    }
    let defaults = config.backend_defaults(Verb::Delegate, backend);
    // A continuation copies again what the chain's calls asked for; the
    // config is read anew, so a path taken out of it is not copied. An
    // inherited path that no longer passes the checks is skipped with a
    // warning rather than refusing the continuation.
    let mut asked: Vec<String> = Vec::new();
    let mut inherited_warnings = Vec::new();
    for p in cont
        .as_ref()
        .map(|c| c.worktree_copy.clone())
        .unwrap_or_default()
    {
        match git::check_worktree_copy(&workspace, std::slice::from_ref(&p)) {
            Ok(_) if !asked.contains(&p) => asked.push(p),
            Ok(_) => {}
            Err(e) => inherited_warnings.push(format!(
                "worktree_copy `{p}` from the earlier job was not copied: {}",
                e.message
            )),
        }
    }
    for p in input.worktree_copy.unwrap_or_default() {
        if !asked.contains(&p) {
            asked.push(p);
        }
    }
    let mut copy_paths = config.worktree_copy();
    for p in &asked {
        if !copy_paths.contains(p) {
            copy_paths.push(p.clone());
        }
    }
    let (mut copy, missing) = git::check_worktree_copy(&workspace, &copy_paths)?;
    // `.worktreeinclude` matches are checked one by one: one that fails is
    // skipped, it does not refuse the job. git runs here, so off the async
    // workers.
    let mut include_warnings = Vec::new();
    // Paths only .worktreeinclude brought in, so their warnings name that
    // source.
    let mut from_include: Vec<std::path::PathBuf> = Vec::new();
    if config.worktree_include() {
        let ws = workspace.clone();
        let asked_paths = copy_paths.clone();
        let asked = copy.clone();
        let (found, warnings) = tokio::task::spawn_blocking(move || {
            let (matches, mut warnings) = git::worktree_include(&ws, &asked_paths)?;
            let matches: Vec<String> = matches
                .into_iter()
                .filter(|p| !asked_paths.contains(p))
                .collect();
            let mut found = Vec::new();
            for (p, checked) in git::check_worktree_copy_each(&ws, &matches)? {
                match checked {
                    // Holds a path asked for by name, which would take its
                    // place: the asked-for path wins, as it always has.
                    Ok(Some(path)) if asked.iter().any(|a| a.starts_with(&path)) => {
                        warnings.push(format!(
                            ".worktreeinclude match `{p}` was not copied because worktree_copy names a path inside it; list `{p}` in worktree_copy to copy all of it"
                        ))
                    }
                    Ok(Some(path)) => found.push(path),
                    // Listed by git but not resolvable: a dangling link.
                    Ok(None) => warnings.push(format!(
                        ".worktreeinclude match `{p}` was not copied: it does not resolve to a file or directory"
                    )),
                    // The check names the path as a worktree_copy one; this
                    // one came from .worktreeinclude, said once.
                    Err(e) => warnings.push(format!(
                        ".worktreeinclude match `{p}` was not copied: {}",
                        e.message
                            .strip_prefix(&format!("worktree_copy `{p}` "))
                            .unwrap_or(&e.message)
                    )),
                }
            }
            Ok::<_, ErrorInfo>((found, warnings))
        })
        .await
        .map_err(|e| ErrorInfo::new(ErrorCode::Internal, format!("worktree_include: {e}")))??;
        include_warnings = warnings;
        for f in found {
            if !copy.contains(&f) {
                from_include.push(f.clone());
                copy.push(f);
            }
        }
    }
    let packed = crate::context::pack(
        &sup,
        &workspace,
        input.context_paths.as_deref(),
        input.from_job.as_deref(),
    )
    .await?;

    let id = sup.new_job_id();
    let dir = sup.job_dir(&id)?;
    let claim_lock: Arc<std::sync::Mutex<Option<secondo_core::ClaimLock>>> = Arc::default();
    // Let go of the claim lock, before anything that takes it.
    let unlock = |lock: &std::sync::Mutex<Option<secondo_core::ClaimLock>>| {
        lock.lock().unwrap_or_else(|e| e.into_inner()).take();
    };
    // A continued job works at the chain's first worktree path: Claude Code
    // finds a session by its working directory.
    let worktree = match &cont {
        Some(c) => {
            let wt = sup.worktree_dir(&c.chain_root);
            // The claim lock is held from here until the job is admitted
            // (or this call fails), so cleanup cannot find the claim
            // expired and take the worktree while this call waits for a
            // slot (#342).
            if let Ok(held) = sup.claim_worktree_held(&wt, &id) {
                *claim_lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(held);
            } else {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(ErrorInfo::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "job {} is already being continued; wait for that job",
                        c.job_id
                    ),
                ));
            }
            // Read after claiming: the claim names, after this job, the
            // owner found under the claim lock (#318).
            // With no recorded job in the claim, the worktree is the
            // chain's first job's, whose name it has, as cleanup takes it:
            // a first job claims nothing, and may have kept its worktree
            // because its work could not be collected (#583).
            let earlier = sup
                .worktree_owner(&wt)
                .or_else(|| Some(c.chain_root.clone()));
            if wt.exists() {
                // A leftover of a job that ended without removing it: its
                // work is collected first, as cleanup would.
                let owner = earlier
                    .as_deref()
                    .and_then(|e| sup.record(e).ok())
                    .filter(|r| r.info.state.is_terminal());
                // The claim lock is held here, so no other server is
                // collecting or removing it. The collector removes the
                // worktree itself, once nothing in it would be lost; one
                // that is still there afterwards holds work that is not
                // safe anywhere else, and the job is not continued over
                // it.
                if let Some(owner) = owner
                    && let Ok(job_dir) = sup.job_dir(&owner.info.id)
                {
                    // git runs here, so off the async workers.
                    let (record, at, collector) = (owner.clone(), wt.clone(), Arc::clone(&sup));
                    let collected = tokio::task::spawn_blocking(move || {
                        collect_orphan(&collector, &record, &job_dir, &at)
                    })
                    .await
                    .unwrap_or(Collected::Kept);
                    match collected {
                        Collected::Removed => {}
                        Collected::Nothing => git::remove_worktree(&workspace, &wt),
                        Collected::Stored(envelope) | Collected::Failed(envelope) => {
                            let _ = sup.store_envelope(&owner.info.id, &envelope);
                        }
                        Collected::Kept => {}
                    }
                    if wt.exists() {
                        let _ = std::fs::write(
                            wt.with_file_name(format!("{}.claim", c.chain_root)),
                            &owner.info.id,
                        );
                        let _ = std::fs::remove_dir_all(&dir);
                        return Err(ErrorInfo::new(
                            ErrorCode::InvalidArgument,
                            format!(
                                "job {} left work at {} that could not be collected, so \
                                 it was not continued; see secondo_job_result for {}",
                                owner.info.id,
                                wt.display(),
                                owner.info.id
                            ),
                        ));
                    }
                } else if std::fs::remove_dir(&wt).is_ok() {
                    // An empty directory, which holds nothing.
                } else {
                    // No finished job is known to have worked there, so
                    // there is nothing to collect it as: it is kept.
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(ErrorInfo::new(
                        ErrorCode::InvalidArgument,
                        format!(
                            "{} holds work of a job that cannot be found, so job {} was not \
                             continued",
                            wt.display(),
                            c.job_id
                        ),
                    ));
                }
            }
            wt
        }
        None => sup.worktree_dir(&id),
    };
    let claimed = cont.as_ref().map(|_| worktree.clone());
    let release = |claimed: &Option<std::path::PathBuf>, id: &str| {
        unlock(&claim_lock);
        if let Some(wt) = claimed {
            secondo_core::Supervisor::release_worktree(wt, id);
        }
    };
    let start = {
        let (ws, base, d, wt) = (
            workspace.clone(),
            cont.as_ref()
                .map(|c| c.commit.clone())
                .or(input.base.clone()),
            dir.clone(),
            worktree.clone(),
        );
        let include = cont.is_none() && input.include_uncommitted.unwrap_or(true);
        tokio::task::spawn_blocking(move || {
            let mut start = git::prepare_delegate(&ws, base.as_deref(), include, &d, &wt)?;
            let (copied, mut warnings) = git::copy_ignored(&start, &ws, &copy, &from_include);
            let fingerprints = git::copy_fingerprints(&start, &copied);
            warnings.extend(fingerprints.warnings);
            start.copied_blobs = fingerprints.blobs;
            start.copied_links = fingerprints.links;
            start.copied_lf_digests = fingerprints.lf_digests;
            start.copied = copied;
            Ok((start, warnings))
        })
        .await
        .map_err(|e| ErrorInfo::new(ErrorCode::Internal, format!("snapshot task failed: {e}")))
        .and_then(|r| r)
    };
    let (start, copy_warnings) = match start {
        Ok(s) => s,
        Err(e) => {
            release(&claimed, &id);
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
    };

    let protect = match write {
        Write::Workspace => secondo_core::git::protected_git_paths(&start.worktree),
        _ => Vec::new(),
    };
    // Run the backend in the worktree's copy of the workspace directory, so
    // a task given from a package of a monorepo runs there; writes stay
    // allowed in the whole worktree.
    let cwd = std::fs::canonicalize(&workspace)
        .ok()
        .and_then(|ws| {
            let root = std::fs::canonicalize(&start.repo_root).ok()?;
            ws.strip_prefix(root).ok().map(Path::to_path_buf)
        })
        .filter(|rel| !rel.as_os_str().is_empty())
        .map(|rel| start.worktree.join(rel))
        .filter(|dir| dir.is_dir());
    let write_root = cwd.as_ref().map(|_| start.worktree.clone());
    // The run's own temporary directory, in the job directory: the shared
    // ones hold other repositories and sessions.
    let tmp_dir = dir.join("tmp");
    let tmp_dir = std::fs::create_dir_all(&tmp_dir).ok().map(|()| tmp_dir);
    let run_dir = cwd.unwrap_or_else(|| start.worktree.clone());
    let job = ask_job(AskRequest {
        git_reads: None,
        protect,
        write_root,
        tmp_dir,
        backend,
        program,
        workspace: run_dir.clone(),
        prompt: match &cont {
            Some(_) => continue_prompt(
                &run_dir,
                &input.task,
                packed.with_context(input.context.as_deref()).as_deref(),
                &start.copied,
            ),
            None => prompt(
                &input.task,
                packed.with_context(input.context.as_deref()).as_deref(),
            ),
        },
        resume: cont.as_ref().map(|c| c.session.clone()),
        warnings: packed
            .warnings
            .into_iter()
            .chain(
                missing
                    .iter()
                    .map(|p| format!("worktree_copy `{p}` does not exist")),
            )
            .chain(copy_warnings)
            .chain(inherited_warnings)
            .chain(include_warnings)
            .collect(),
        model: input.model.or(defaults.model),
        effort: input.effort.or(defaults.effort),
        profile: input.profile.or(defaults.profile),
        codex_home: app.probe.codex_home.clone(),
        cli_version: None,
        structured: None,
        // Kept, so `continue_from` can resume it.
        persist_session: true,
        extra_args,
        inherit_sandbox,
        write,
    });
    let timeout = Duration::from_secs(
        input
            .timeout_seconds
            .or(config.timeout_seconds(Verb::Delegate))
            .unwrap_or(DEFAULT_TIMEOUT_SECONDS)
            .max(1),
    );
    let origin = cont.as_ref().map(|c| Origin {
        job_id: c.job_id.clone(),
        chain_root: c.chain_root.clone(),
        base: c.origin_base.clone(),
        includes_uncommitted: c.origin_includes_uncommitted,
        take_job: c.origin_take_job.clone(),
    });
    // What collecting needs, so the work can still be collected if this
    // server goes away before the job ends.
    let plan = CollectPlan {
        worktree_subdir: run_dir
            .strip_prefix(&start.worktree)
            .ok()
            .and_then(Path::to_str)
            .map(str::to_owned),
        start: start.clone(),
        origin,
        worktree_copy: asked,
    };
    let written = serde_json::to_string(&plan)
        .map_err(|e| e.to_string())
        .and_then(|text| std::fs::write(dir.join(COLLECT_PLAN), text).map_err(|e| e.to_string()));
    if let Err(e) = written {
        unlock(&claim_lock);
        match &claimed {
            Some(path) => {
                let (root, wt) = (start.repo_root.clone(), start.worktree.clone());
                secondo_core::Supervisor::remove_claimed(path, &id, move || {
                    git::remove_worktree(&root, &wt);
                });
            }
            None => git::remove_worktree(&start.repo_root, &start.worktree),
        }
        let _ = std::fs::remove_dir_all(&dir);
        return Err(ErrorInfo::new(
            ErrorCode::Internal,
            format!("could not write the job's {COLLECT_PLAN}: {e}"),
        ));
    }
    let job_id = id.clone();
    // Set once the backend ran: from then on the worktree may hold its
    // work, and is removed only through `remove_collected` (#583). Never
    // set when the job was not admitted and nothing ran.
    let ran = Arc::new(AtomicBool::new(false));
    let collected: Arc<std::sync::Mutex<Option<Collection>>> = Arc::default();
    let plan = Arc::new(plan);
    let after_run = {
        let (ran, collected) = (Arc::clone(&ran), Arc::clone(&collected));
        let (plan, sup, job_dir) = (Arc::clone(&plan), Arc::clone(&sup), dir.clone());
        Box::new(move |envelope: &mut Envelope| {
            ran.store(true, Ordering::SeqCst);
            record_commands(backend, &job_dir, &job_id, envelope);
            // Under the worktree's lock: another server that took this
            // job for an orphan may be collecting it.
            let lock = secondo_core::Supervisor::lock_worktree(&plan.start.worktree);
            let made = collect_or_keep(&plan.start.worktree, envelope, |envelope| {
                // Without the lock nothing is collected: the worktree is
                // kept, and cleanup collects it.
                if let Err(e) = &lock {
                    let why = format!("could not lock the worktree: {e}");
                    note_kept(envelope, &plan.start.worktree, &why);
                    return Err(why);
                }
                collect(
                    &sup,
                    &plan,
                    &job_id,
                    &job_dir,
                    envelope,
                    CollectMode::Completed,
                )
            });
            drop(lock);
            *collected.lock().unwrap_or_else(|e| e.into_inner()) = made;
        }) as secondo_core::AfterRun
    };
    let (root, wt) = (start.repo_root.clone(), start.worktree.clone());
    let finish_claim = claimed.clone();
    let finish_tmp = dir.join("tmp");
    let finish_id = id.clone();
    let finish_lock = claim_lock.clone();
    let (finish_plan, finish_sup, finish_dir) = (Arc::clone(&plan), Arc::clone(&sup), dir.clone());
    let on_finish = Box::new(move || {
        let _ = std::fs::remove_dir_all(&finish_tmp);
        // Run when admission fails, while this call still holds the lock.
        finish_lock.lock().unwrap_or_else(|e| e.into_inner()).take();
        if !ran.load(Ordering::SeqCst) {
            // Nothing ran there. A continuation whose claim another job
            // took over (it expired while this server was suspended, say)
            // leaves that job's worktree. The check and the removal hold
            // the claim lock together (#318).
            match &finish_claim {
                Some(path) => {
                    let (root, wt) = (root.clone(), wt.clone());
                    secondo_core::Supervisor::remove_claimed(path, &finish_id, move || {
                        git::remove_worktree(&root, &wt);
                    });
                }
                None => git::remove_worktree(&root, &wt),
            }
            return;
        }
        // The backend ran. Its work stays where it is unless the stored
        // result is this job's last collection and the worktree still
        // holds exactly what was collected. A worktree that is kept keeps
        // its claim, so the next cleanup collects it under this job.
        let Some(collection) = collected.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let removed = {
            let Ok(_lock) = secondo_core::Supervisor::lock_worktree(&wt) else {
                return;
            };
            // Another job may have taken the path since: a continuation
            // that collected this worktree and made its own there.
            let ours = match &finish_claim {
                Some(path) => secondo_core::Supervisor::holds_claim(path, &finish_id),
                None => secondo_core::Supervisor::claim_holder(&wt)
                    .is_none_or(|holder| holder == finish_id),
            };
            ours && remove_collected(
                &finish_sup,
                &finish_plan,
                &finish_id,
                &finish_dir,
                &collection,
            )
            .is_ok()
        };
        if removed && let Some(path) = &finish_claim {
            secondo_core::Supervisor::release_worktree(path, &finish_id);
        }
    }) as secondo_core::OnFinish;
    // While waiting for a slot, a continuation keeps its claim fresh, so
    // the claim does not expire and let another job take the worktree.
    // Set when the wait ends because another job took the claim over,
    // with that job if known: the error then says so (#346). Read here,
    // since the claim is released before `start_waiting` returns.
    let lost: std::sync::Mutex<Option<Option<String>>> = std::sync::Mutex::new(None);
    let keep_waiting = || {
        // A claim lost while waiting (another job took it over after it
        // expired) ends the wait.
        if let Some(wt) = &claimed
            && !secondo_core::Supervisor::refresh_claim(wt, &id)
        {
            if !secondo_core::Supervisor::holds_claim(wt, &id)
                && let Ok(mut lost) = lost.lock()
            {
                *lost = Some(secondo_core::Supervisor::claim_holder(wt));
            }
            return false;
        }
        !ctx.is_cancelled()
    };
    let info = sup
        .start_waiting(
            JobRequest {
                id: Some(id.clone()),
                kind: "delegate".to_string(),
                backend: backend.program().to_string(),
                workspace: std::fs::canonicalize(&workspace).unwrap_or(workspace),
                resolved: {
                    let mut resolved = job.resolved;
                    chosen.record(&mut resolved);
                    resolved
                },
                spec: job.spec,
                timeout,
                parser: job.parser,
                on_finish: Some(on_finish),
                host_session: crate::serve::host_session(ctx),
                after_run: Some(after_run),
            },
            slot_wait(input.wait_for_slot_seconds),
            &keep_waiting,
        )
        .await;
    // A continuation that stopped waiting because another job took its
    // worktree over says so: waiting longer would not help (#346).
    let lost = lost.into_inner().ok().flatten();
    let info = info.map_err(|e| match lost {
        Some(holder) if e.code == ErrorCode::ConcurrencyLimit => {
            let by = holder.map(|h| format!(" by job {h}")).unwrap_or_default();
            ErrorInfo::new(
                ErrorCode::InvalidArgument,
                format!(
                    "the worktree of job {} was taken over{by} while this call waited for a \
                     slot, so it was not continued",
                    cont.as_ref().map_or("", |c| c.job_id.as_str())
                ),
            )
        }
        _ => e,
    });
    let info = match info {
        Ok(info) => info,
        Err(e) => {
            // `on_finish` ran on every refusal, and released the claim
            // with the worktree, under one lock.
            unlock(&claim_lock);
            if sup.record(&id).is_err() {
                let _ = std::fs::remove_dir_all(&dir);
            }
            return Err(e);
        }
    };
    // Recorded as running: its claim now holds without the lock.
    unlock(&claim_lock);
    sup.wait(
        &info.id,
        wait_duration(input.wait_seconds.or(config.wait_seconds(Verb::Delegate))),
        progress_reporter(ctx),
    )
    .await
}

/// The job-directory file that holds a delegate job's [`CollectPlan`].
const COLLECT_PLAN: &str = "collect.json";

/// What collecting a delegate job's worktree needs, written when it starts.
#[derive(serde::Serialize, Deserialize)]
struct CollectPlan {
    start: DelegateStart,
    origin: Option<Origin>,
    worktree_copy: Vec<String>,
    /// The backend's actual directory relative to the worktree. An empty
    /// string means the root. Older plans did not record this path.
    worktree_subdir: Option<String>,
}

/// Collect the worktree a finished delegate job left, as cleanup or a
/// continuation comes to it, and remove it once nothing in it would be
/// lost. The caller holds the worktree's claim lock.
///
/// Whatever is there is collected from its actual state: the work of a
/// job whose server went away before it could collect, of one whose own
/// collection failed, or changes made in the worktree after its result
/// was stored. A worktree that cannot be shown to be safe elsewhere is
/// kept, and the job's result says where it is.
pub(crate) fn collect_orphan(
    sup: &secondo_core::Supervisor,
    record: &secondo_core::db::JobRecord,
    job_dir: &Path,
    worktree: &Path,
) -> Collected {
    if record.info.kind != "delegate" {
        return Collected::Nothing;
    }
    // An empty directory holds nothing: `remove_dir` removes no other.
    if std::fs::remove_dir(worktree).is_ok() {
        return Collected::Nothing;
    }
    let Some(envelope) = record.envelope.clone() else {
        return Collected::Kept;
    };
    let result = envelope.result.as_ref();
    // Collected before: by this version (it names a collection) or an
    // earlier one (it has `branch`, null when nothing changed).
    let collected_before =
        result.is_some_and(|r| r.get(COLLECTION).is_some() || r.get("branch").is_some());
    // Its own server tried and could not, and kept the worktree (#583):
    // collecting is tried again.
    let retry = envelope
        .warnings
        .iter()
        .any(|w| w.starts_with(COLLECT_FAILED));
    let id = &record.info.id;
    let failed = |mut envelope: Envelope, why: String| {
        let warning = if retry || collected_before {
            format!(
                "{RETRY_FAILED} {} could still not be collected ({why}); the worktree is kept \
                 and collecting is tried again at the next cleanup",
                worktree.display()
            )
        } else {
            format!(
                "the server that ran this job exited before it finished, and what the run left \
                 at {} could not be collected ({why}); the worktree is kept and collecting is \
                 tried again at the next cleanup",
                worktree.display()
            )
        };
        // One line for the latest attempt, not one for each cleanup.
        envelope.warnings.retain(|w| !w.starts_with(RETRY_FAILED));
        if !envelope.warnings.contains(&warning) {
            envelope.warnings.push(warning);
        }
        // A job its server never finished has no result yet.
        let result = envelope.result.get_or_insert_with(|| json!({}));
        if !result.is_object() {
            *result = json!({ "answer": result.clone() });
        }
        if let Some(obj) = result.as_object_mut() {
            obj.insert(
                KEPT_WORKTREE.to_string(),
                json!(worktree.display().to_string()),
            );
        }
        // Nothing new to say: the stored result already says it.
        if record.envelope.as_ref() == Some(&envelope) {
            return Collected::Kept;
        }
        Collected::Failed(envelope)
    };
    // No plan: there is nothing to collect it with, and nothing shows
    // that its work is anywhere else, so it is kept.
    let plan_path = job_dir.join(COLLECT_PLAN);
    match plan_path.try_exists() {
        Ok(true) => {}
        Ok(false) => {
            return failed(envelope, format!("the job has no {COLLECT_PLAN}"));
        }
        Err(e) => {
            return failed(
                envelope,
                format!("{COLLECT_PLAN} could not be checked: {e}"),
            );
        }
    }
    let plan = match std::fs::read_to_string(&plan_path)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str::<CollectPlan>(&t).map_err(|e| e.to_string()))
    {
        Ok(plan) => plan,
        Err(e) => return failed(envelope, format!("{COLLECT_PLAN} could not be read: {e}")),
    };
    // The directory itself, never a link put in its place.
    if std::fs::symlink_metadata(worktree).is_ok_and(|m| m.file_type().is_symlink()) {
        return failed(envelope, "the worktree path is a symlink".to_string());
    }
    // A plan written for this job names this worktree; anything else
    // (a moved state directory, say) is kept for a person to look at.
    let same = std::fs::canonicalize(&plan.start.worktree)
        .ok()
        .zip(std::fs::canonicalize(worktree).ok())
        .is_some_and(|(a, b)| a == b);
    if !same {
        return failed(
            envelope,
            format!(
                "its plan names the worktree {}",
                plan.start.worktree.display()
            ),
        );
    }
    // Refs and objects go only to the repository the job was made
    // from, known by its common git directory. If the saved checkout is
    // not a checkout of it now (a linked checkout removed since, or a
    // clone in its place), nothing is collected and the worktree is kept
    // for a person (#318): collecting elsewhere would also check copied
    // files against the wrong tree.
    let common = plan
        .start
        .git_dir
        .parent()
        .and_then(Path::parent)
        .and_then(|c| std::fs::canonicalize(c).ok());
    if common.is_none() || git::common_dir(&plan.start.repo_root) != common {
        return failed(
            envelope,
            format!(
                "{} is no longer a checkout of the repository the job was made from",
                plan.start.repo_root.display()
            ),
        );
    }
    let mut collected = envelope.clone();
    // An earlier failure no longer describes the result.
    collected
        .warnings
        .retain(|w| !w.starts_with(COLLECT_FAILED) && !w.starts_with(RETRY_FAILED));
    if let Some(result) = collected.result.as_mut().and_then(Value::as_object_mut) {
        result.remove(KEPT_WORKTREE);
    }
    let collection = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        collect(sup, &plan, id, job_dir, &mut collected, CollectMode::Later)
    })) {
        Ok(Ok(collection)) => collection,
        Ok(Err(why)) => return failed(envelope, why),
        Err(_) => return failed(envelope, "the collector panicked".to_string()),
    };
    // The stored result is this collection already: only the removal was
    // left to do.
    let stored = result
        .is_some_and(|r| r[COLLECTION]["generation"] == json!(collection.generation))
        && sup
            .collections(id)
            .ok()
            .and_then(|mut all| all.pop())
            .is_some_and(|last| last.generation == collection.generation && last.done);
    if !stored {
        collected.warnings.push(
            if retry {
                "the changes could not be collected when the job ended; what the run left in \
                 the worktree was collected later"
            } else if collected_before {
                "the worktree was still there after the result was stored, and holds what \
                 this result was made from"
            } else {
                "the server that ran this job exited before it finished; what the run left in \
                 the worktree was collected later"
            }
            .to_string(),
        );
        if let Err(why) = sup.store_envelope(id, &collected) {
            return failed(envelope, why);
        }
    }
    match remove_collected(sup, &plan, id, job_dir, &collection) {
        Ok(()) => Collected::Removed,
        // Stored, and safe where it is: the next cleanup looks again.
        Err(_) => Collected::Kept,
    }
}

/// Commit what the backend left, and put the branch, changed files and how
/// to take the change into the result. Runs whether or not the job
/// succeeded, so partial work is kept.
/// Commands listed in the result; the resource has all of them.
const RESULT_COMMANDS: usize = 100;

/// Characters of each command line in the result.
const RESULT_COMMAND_CHARS: usize = 300;

/// Read the commands from the job log, write them all to `commands.json`,
/// and add the first ones to the result.
fn record_commands(backend: BackendKind, job_dir: &Path, job_id: &str, envelope: &mut Envelope) {
    use std::io::BufRead;
    let all = match std::fs::File::open(job_dir.join("log.jsonl")) {
        Ok(f) => secondo_backends::commands::commands(
            backend,
            std::io::BufReader::new(f)
                .split(b'\n')
                .map_while(Result::ok)
                .filter_map(|line| String::from_utf8(line).ok()),
        ),
        Err(_) => Vec::new(),
    };
    let text = serde_json::to_string_pretty(&all).unwrap_or_else(|_| "[]".to_string());
    let written = std::fs::write(job_dir.join("commands.json"), text).is_ok();
    let result = envelope.result.get_or_insert_with(|| json!({}));
    if !result.is_object() {
        *result = json!({ "answer": result.clone() });
    }
    if let Some(obj) = result.as_object_mut() {
        // Short command lines in the result; the resource has them whole.
        let shown: Vec<_> = all
            .iter()
            .take(RESULT_COMMANDS)
            .cloned()
            .map(|mut c| {
                c.shorten(RESULT_COMMAND_CHARS);
                c
            })
            .collect();
        obj.insert("commands".to_string(), json!(shown));
        obj.insert("commands_total".to_string(), json!(all.len()));
        if written {
            obj.insert(
                "commands_resource".to_string(),
                json!(format!("secondo://jobs/{job_id}/commands")),
            );
        }
    }
}

/// The start of the warning [`collect`] adds when it fails.
const COLLECT_FAILED: &str = "could not collect the changes";

/// The start of the warning [`collect_orphan`] adds when a later attempt at
/// a kept worktree fails too.
const RETRY_FAILED: &str = "what the run left at";

/// The result field that names the worktree kept because collecting failed.
const KEPT_WORKTREE: &str = "kept_worktree";

/// Say in the result that collecting failed and where the work is kept.
fn note_kept(envelope: &mut Envelope, worktree: &Path, why: &str) {
    let kept = worktree.display().to_string();
    envelope.warnings.push(format!(
        "{COLLECT_FAILED}: {why}; what the run left is kept in the worktree {kept}, and \
         collecting is tried again at a later cleanup"
    ));
    let result = envelope.result.get_or_insert_with(|| json!({}));
    if !result.is_object() {
        *result = json!({ "answer": result.clone() });
    }
    if let Some(obj) = result.as_object_mut() {
        obj.insert(KEPT_WORKTREE.to_string(), json!(kept));
    }
}

/// Run a job's own collection, and return what it collected. A
/// collector that panics fails the job, as it did when the supervisor
/// caught the panic, but the result keeps what the backend returned and
/// names the kept worktree like any other failed collection (#583).
fn collect_or_keep<T>(
    worktree: &Path,
    envelope: &mut Envelope,
    collector: impl FnOnce(&mut Envelope) -> Result<T, String>,
) -> Option<T> {
    let run = std::panic::AssertUnwindSafe(|| collector(&mut *envelope));
    match std::panic::catch_unwind(run) {
        Ok(collected) => collected.ok(),
        Err(panic) => {
            let why = panic
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "no message".to_string());
            let why = format!("the collector panicked: {why}");
            note_kept(envelope, worktree, &why);
            envelope.ok = false;
            if let Some(job) = &mut envelope.job {
                job.state = secondo_core::JobState::Failed;
            }
            envelope.error = Some(ErrorInfo::new(
                ErrorCode::Internal,
                format!("collecting the result failed: {why}"),
            ));
            envelope.next_step = None;
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CollectMode {
    /// The job has just ended, on its own server.
    Completed,
    /// A later collection, by cleanup or before a continuation.
    Later,
}

/// The result field that names the collection a result was made by.
const COLLECTION: &str = "collection";

/// The directory, in a job's directory, for the private copies of the
/// index a collection works on.
const COLLECT_SCRATCH: &str = "collect";

/// Where a worktree is moved, in its job's directory, while it is checked
/// one last time before it is removed.
const HOLDING: &str = "removing";

/// A delegate collection that was made and recorded: its number among
/// the job's collections, and what the worktree held.
#[derive(Debug, Clone)]
struct Collection {
    generation: i64,
    snapshot: git::DelegateSnapshot,
}

/// Where a collection can be stopped, to see what one that died there
/// leaves and what the next attempt does with it. Only tests stop one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
enum StopAfter {
    /// The worktree was captured as commits.
    Capture,
    /// The intent was recorded.
    Intent,
    /// The ref was created.
    Ref,
    /// The patch and the recovery pack were saved.
    Saved,
}

/// Collect what the backend left in a delegate job's worktree, and put
/// the ref, commit, changed files and how to take the change into the
/// result. Runs whether or not the job succeeded, so partial work is kept.
///
/// Nothing is written to the worktree's `HEAD`, to its index, or to any
/// ref that exists. In order: the worktree is captured as commits; the
/// attempt is recorded, with a ref name no attempt has used; the ref is
/// created, only if there is none of that name; the patch and a pack of
/// the commits are saved in the job's directory. The caller then stores
/// the result, which names the collection, and only after that may the
/// worktree be removed ([`remove_collected`]).
///
/// An attempt that stopped anywhere is safe to repeat: one that was
/// recorded and still describes the worktree exactly is gone on with, and
/// anything else is left as it is and a new one is made.
fn collect(
    sup: &secondo_core::Supervisor,
    plan: &CollectPlan,
    job_id: &str,
    job_dir: &Path,
    envelope: &mut Envelope,
    mode: CollectMode,
) -> Result<Collection, String> {
    collect_until(sup, plan, job_id, job_dir, envelope, mode, None)
        .map(|collection| collection.expect("a collection that is not stopped is made"))
}

fn collect_until(
    sup: &secondo_core::Supervisor,
    plan: &CollectPlan,
    job_id: &str,
    job_dir: &Path,
    envelope: &mut Envelope,
    mode: CollectMode,
    stop: Option<StopAfter>,
) -> Result<Option<Collection>, String> {
    let start = &plan.start;
    let origin = plan.origin.as_ref();
    let worktree_copy = &plan.worktree_copy;
    let kept = |envelope: &mut Envelope, why: String| {
        // The caller keeps the worktree: when the job has just ended,
        // the result says where it is (#583).
        if mode == CollectMode::Completed {
            note_kept(envelope, &start.worktree, &why);
        }
        why
    };
    let made = make_collection(sup, plan, job_id, job_dir, mode, stop);
    let made = match made {
        Ok(Some(made)) => made,
        Ok(None) => return Ok(None),
        Err(why) => return Err(kept(envelope, why)),
    };
    let Made {
        generation,
        nonce,
        reference,
        capture,
        commit,
        source,
        diff_bytes,
        patch_error,
        pack,
    } = made;
    let changes = git::DelegateChanges {
        head: commit.clone(),
        diff_bytes,
        ..capture.changes.clone()
    };
    let changes: Result<(git::DelegateChanges, Option<ErrorInfo>), ErrorInfo> =
        Ok((changes, patch_error));
    let fields = match changes {
        Ok((changes, patch_error)) => {
            let diff = changes
                .head
                .as_ref()
                .filter(|_| patch_error.is_none())
                .map(|_| format!("secondo://jobs/{job_id}/diff"));
            if let Some(error) = patch_error {
                envelope.warnings.push(format!(
                    "could not save the delegate patch: {}",
                    error.message
                ));
            }
            if capture.off_base {
                envelope.warnings.push(
                    "the worktree's HEAD was not at or after the commit the job started from, \
                     so the result is one commit with the worktree's files on that commit; \
                     what HEAD named is kept in the recovery pack"
                        .to_string(),
                );
            }
            if source.is_some() {
                envelope.warnings.push(
                    "the result leaves out some of what the worktree held (files left out on \
                     purpose, content staged and then changed, or the run's own commits); it \
                     is kept in the recovery pack, as the commit `recovery.source` names"
                        .to_string(),
                );
            }
            if !changes.removed_git_entries.is_empty() {
                envelope.warnings.push(format!(
                    "removed .git entries the run created inside the worktree, which secondo \
                     does not collect: {}",
                    changes.removed_git_entries.join(", ")
                ));
            }
            if !changes.left_out_under_copies.is_empty() {
                let n = changes.left_out_under_copies.len();
                let mut shown: Vec<&str> = changes
                    .left_out_under_copies
                    .iter()
                    .take(20)
                    .map(String::as_str)
                    .collect();
                let more = format!("and {} more", n.saturating_sub(20));
                if n > 20 {
                    shown.push(&more);
                }
                envelope.warnings.push(format!(
                    "left out {n} file(s) the run created or changed under worktree_copy paths \
                     (compared with the workspace now), which never go in the commit: {}",
                    shown.join(", ")
                ));
            }
            if !changes.left_out_copies_elsewhere.is_empty() {
                envelope.warnings.push(format!(
                    "put back to the base {} file(s) that held a worktree_copy file's content \
                     under another name, or named a copy in another case: {}",
                    changes.left_out_copies_elsewhere.len(),
                    changes
                        .left_out_copies_elsewhere
                        .iter()
                        .take(20)
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if !changes.removed_symlinks.is_empty() {
                envelope.warnings.push(format!(
                    "left out symlink changes that could point outside the repository, or \
                     make an existing link do so; these paths keep their base version: {}",
                    changes.removed_symlinks.join(", ")
                ));
            }
            if !changes.unresolved_links.is_empty() {
                envelope.warnings.push(format!(
                    "could not follow these base links to the end (too many links, or a target \
                     that cannot be read or depends on the process following it), so every \
                     new symlink was left out: {}",
                    changes.unresolved_links.join(", ")
                ));
            }
            if changes.squashed {
                envelope.warnings.push(
                    "the run's own commits changed symlinks, or the job copied worktree_copy \
                     paths, so the result is one commit with the checked tree instead of them"
                        .to_string(),
                );
            }
            // `take` brings in the whole chain, from where the first job
            // started.
            let take_from = match origin {
                Some(o) => DelegateStart {
                    base: o.base.clone(),
                    includes_uncommitted: o.includes_uncommitted,
                    ..start.clone()
                },
                None => start.clone(),
            };
            // When the job left no commit, its final tree is the one it
            // started from. It may still contain earlier changes.
            let final_head = changes.head.as_deref().unwrap_or(&start.base);
            let no_net_changes =
                origin.is_some() && git::same_tree(&start.repo_root, &take_from.base, final_head);
            let take = if no_net_changes {
                None
            } else {
                changes
                    .head
                    .as_deref()
                    .map(|head| take_steps(&take_from, head))
            };
            if git::paths_differ_only_by_case(changes.changed_files.iter().map(String::as_str))
                || (take.is_some()
                    && take_from.base != start.base
                    && git::delegate_changed_paths(&start.repo_root, &take_from.base, final_head)
                        .is_ok_and(|paths| {
                            git::paths_differ_only_by_case(paths.iter().map(String::as_str))
                        }))
            {
                envelope.warnings.push(CASE_ONLY_PATCH_WARNING.to_string());
            }
            let take_note = if no_net_changes {
                Some(
                    "The delegate chain has no net changes to apply against its starting tree."
                        .to_string(),
                )
            } else if changes.changed_files.is_empty() && take.is_none() {
                origin.and_then(|o| o.take_job.as_ref()).map(|job| {
                    format!(
                        "This continuation made no new changes. Call `secondo_job_result` with `job_id` set to `{job}` for the earlier take instructions."
                    )
                })
            } else {
                take.as_ref()
                    .filter(|_| take_from.includes_uncommitted)
                    .map(|_| TAKE_NOTE_UNCOMMITTED.to_string())
            };
            json!({
                // The ref this collection created at `commit`, in the
                // caller's repository, and the collection itself. No
                // branch is made: `branch` stays, as null, for readers of
                // earlier results.
                "branch": Value::Null,
                "ref": reference,
                "commit": commit,
                COLLECTION: {"generation": generation, "nonce": nonce},
                // A copy of the commits in the job's directory, which does
                // not depend on the ref: `git unpack-objects < <pack>`
                // brings them back into the repository.
                "recovery": pack.as_ref().map(|pack| json!({
                    "pack": pack.display().to_string(),
                    "commit": commit,
                    "source": source,
                })),
                "base": start.base,
                // The git directory that holds the ref: the
                // workspace can be a linked worktree that is removed later.
                "repository": start
                    .git_dir
                    .parent()
                    .and_then(Path::parent)
                    .map(|common| common.display().to_string()),
                "includes_uncommitted": start.includes_uncommitted,
                "changed_files": changes.changed_files,
                "diff_stat": changes.stat,
                "diff_bytes": changes.diff_bytes,
                "diff": diff,
                "take": take,
                "take_note": take_note,
                "continued_from": origin.map(|o| &o.job_id),
                "chain_root": origin.map(|o| &o.chain_root),
                "chain_base": origin.map(|o| &o.base),
                "chain_includes_uncommitted": origin.map(|o| o.includes_uncommitted),
                "worktree_subdir": plan.worktree_subdir,
                // As asked, so a continuation copies them again.
                "worktree_copy": (!worktree_copy.is_empty()).then_some(worktree_copy),
            })
        }
        Err(e) => return Err(kept(envelope, e.message)),
    };
    let result = envelope.result.get_or_insert_with(|| json!({}));
    if !result.is_object() {
        *result = json!({ "answer": result.clone() });
    }
    if let (Some(obj), Value::Object(add)) = (result.as_object_mut(), fields) {
        obj.extend(add);
    }
    Ok(Some(Collection {
        generation,
        snapshot: capture.snapshot,
    }))
}

/// What [`make_collection`] made.
struct Made {
    generation: i64,
    nonce: String,
    reference: Option<String>,
    capture: git::DelegateCapture,
    commit: Option<String>,
    source: Option<String>,
    diff_bytes: u64,
    patch_error: Option<ErrorInfo>,
    pack: Option<std::path::PathBuf>,
}

/// The steps of [`collect`] that touch the repository and the state
/// database, up to and including the saved patch and pack.
fn make_collection(
    sup: &secondo_core::Supervisor,
    plan: &CollectPlan,
    job_id: &str,
    job_dir: &Path,
    mode: CollectMode,
    stop: Option<StopAfter>,
) -> Result<Option<Made>, String> {
    let start = &plan.start;
    let root = &start.repo_root;
    // A removal that stopped after moving the worktree aside: it goes
    // back, and is looked at like any other.
    let holding = job_dir.join(HOLDING);
    if !start.worktree.exists() && holding.is_dir() {
        std::fs::rename(&holding, &start.worktree)
            .map_err(|e| format!("could not put the worktree back: {e}"))?;
    }
    let message = format!("secondo delegate {job_id}");
    let capture = git::capture_delegate(start, &message, &job_dir.join(COLLECT_SCRATCH))
        .map_err(|e| e.message)?;
    if stop == Some(StopAfter::Capture) {
        return Ok(None);
    }
    let worktree = start.worktree.display().to_string();
    let git_dir = start.git_dir.display().to_string();
    // The last attempt is gone on with only if it describes this worktree
    // exactly: the same `HEAD`, index and files, not just the same result
    // tree, and commits that are still there with the trees made now.
    let same_commit = |recorded: &Option<String>, now: &Option<String>| match (recorded, now) {
        (None, None) => true,
        (Some(recorded), Some(now)) => {
            git::resolve_commit(root, recorded).is_some() && git::same_tree(root, recorded, now)
        }
        _ => false,
    };
    let resumed = sup.collections(job_id)?.pop().filter(|last| {
        let was = &last.intent;
        was.worktree == worktree
            && was.git_dir == git_dir
            && was.head == capture.snapshot.head
            && was.index_id == capture.snapshot.index
            && was.files == capture.snapshot.files
            && same_commit(&was.commit, &capture.commit)
            && same_commit(&was.source, &capture.source)
    });
    let mut attempt = resumed;
    // A ref in the way of a recorded name is never moved: a new attempt
    // takes a new name. Once is enough, since no one else knows it.
    for _ in 0..2 {
        let record = match attempt.take() {
            Some(record) => record,
            None => {
                let nonce = secondo_core::Supervisor::new_nonce();
                let intent = secondo_core::db::CollectionIntent {
                    job_id: job_id.to_string(),
                    reference: capture
                        .commit
                        .as_ref()
                        .map(|_| format!("refs/secondo/jobs/{job_id}/{nonce}")),
                    nonce,
                    server_id: sup.server_id().to_string(),
                    worktree: worktree.clone(),
                    git_dir: git_dir.clone(),
                    head: capture.snapshot.head.clone(),
                    index_id: capture.snapshot.index.clone(),
                    files: capture.snapshot.files.clone(),
                    commit: capture.commit.clone(),
                    source: capture.source.clone(),
                };
                // Recorded before the ref exists: a ref with no record was
                // not made here, and a record with no ref was not created.
                let generation = sup.begin_collection(&intent)?;
                secondo_core::db::CollectionRecord {
                    intent,
                    generation,
                    done: false,
                }
            }
        };
        if stop == Some(StopAfter::Intent) {
            return Ok(None);
        }
        let intent = &record.intent;
        if let (Some(reference), Some(commit)) = (&intent.reference, &intent.commit) {
            let at = git::ref_commit(root, reference).or_else(|| {
                // Created only: the update fails if a ref of the name
                // exists, and a symbolic ref is not followed.
                let _ = git::create_ref(root, reference, commit);
                git::ref_commit(root, reference)
            });
            if at.as_deref() != Some(commit.as_str()) {
                continue;
            }
        }
        if stop == Some(StopAfter::Ref) {
            return Ok(None);
        }
        let diff_path = job_dir.join("diff.patch");
        let (diff_bytes, patch_error) = match &intent.commit {
            Some(commit) => match git::write_delegate_patch(start, commit, &diff_path) {
                Ok(bytes) => (bytes, None),
                // A later collection still has the worktree, and tries
                // again; a job that has just ended reports it.
                Err(e) if mode == CollectMode::Later => return Err(e.message),
                Err(e) => (0, Some(e)),
            },
            None => {
                let _ = std::fs::write(&diff_path, "");
                (0, None)
            }
        };
        // The copy that does not depend on the ref. Without it the
        // worktree is the only other copy, so collection fails and the
        // worktree stays.
        let wants: Vec<&str> = intent
            .commit
            .iter()
            .chain(&intent.source)
            .map(String::as_str)
            .collect();
        let pack = if wants.is_empty() {
            None
        } else {
            let name = format!("recovery-{}", record.generation);
            Some(
                git::save_recovery_pack(root, job_dir, &name, &wants, &start.base)
                    .map_err(|e| format!("could not save the recovery pack: {e}"))?,
            )
        };
        if stop == Some(StopAfter::Saved) {
            return Ok(None);
        }
        return Ok(Some(Made {
            generation: record.generation,
            nonce: intent.nonce.clone(),
            reference: intent.reference.clone(),
            commit: intent.commit.clone(),
            source: intent.source.clone(),
            capture,
            diff_bytes,
            patch_error,
            pack,
        }));
    }
    Err("a ref was in the way of the result, twice".to_string())
}

/// Remove a delegate job's worktree, if nothing in it would be lost. The
/// caller holds the worktree's claim lock, which keeps other servers out.
///
/// It is removed only when `collection` is the job's last, its result is
/// stored and names it, its ref is at its commit, the recovery pack holds
/// its commits, and the worktree holds exactly what was collected, both
/// before and after it is moved out of the way of anything that would
/// write to it by its path.
fn remove_collected(
    sup: &secondo_core::Supervisor,
    plan: &CollectPlan,
    job_id: &str,
    job_dir: &Path,
    collection: &Collection,
) -> Result<(), String> {
    let start = &plan.start;
    let root = &start.repo_root;
    let last = sup
        .collections(job_id)?
        .pop()
        .filter(|last| last.generation == collection.generation && last.done)
        .ok_or("the collection is not the job's last stored one")?;
    let record = sup.record(job_id).map_err(|e| e.message)?;
    let result = record
        .envelope
        .as_ref()
        .and_then(|envelope| envelope.result.as_ref())
        .filter(|result| result[COLLECTION]["generation"] == json!(collection.generation))
        .ok_or("the stored result does not name the collection")?;
    let intent = &last.intent;
    if let (Some(reference), Some(commit)) = (&intent.reference, &intent.commit)
        && git::ref_commit(root, reference).as_deref() != Some(commit.as_str())
    {
        return Err(format!("{reference} is not at the collected commit"));
    }
    let wants: Vec<&str> = intent
        .commit
        .iter()
        .chain(&intent.source)
        .map(String::as_str)
        .collect();
    if !wants.is_empty() {
        let pack = result["recovery"]["pack"]
            .as_str()
            .ok_or("the stored result names no recovery pack")?;
        git::verify_recovery_pack(root, Path::new(pack), &wants)?;
    }
    let expect = git::DelegateSnapshot::new(
        intent.head.clone(),
        intent.index_id.clone(),
        intent.files.clone(),
    );
    if expect != collection.snapshot {
        return Err("the collection is not the one recorded".to_string());
    }
    git::remove_captured_worktree(
        start,
        &expect,
        &job_dir.join(COLLECT_SCRATCH),
        &job_dir.join(HOLDING),
    )
}

/// `git apply` from the repository root, wherever it is run: from a
/// subdirectory, plain `git apply` skips every path outside it and exits 0.
pub const APPLY_FROM_ROOT: &str = "git -C \"$(git rev-parse --show-toplevel)\" apply";

/// How to bring the change into the caller's tree.
/// The note that goes with `take` for a job that includes uncommitted
/// changes. `take` itself holds only commands.
pub(crate) const TAKE_NOTE_UNCOMMITTED: &str = "The result starts from a snapshot of your \
     uncommitted changes, so apply it to a tree that still has them.";

fn apply_patch_step(base: &str, commit: &str) -> String {
    let args = git::PATCH_DIFF_ARGS.join(" ");
    format!("git diff {args} {base} {commit} | {APPLY_FROM_ROOT}")
}

fn take_steps(start: &DelegateStart, commit: &str) -> Vec<String> {
    let base = &start.base;
    if start.includes_uncommitted {
        vec![apply_patch_step(base, commit)]
    } else {
        vec![
            format!("git cherry-pick {base}..{commit}"),
            apply_patch_step(base, commit),
        ]
    }
}

#[cfg(test)]
mod tests {

    /// A collector that panics fails the job and leaves the kept
    /// worktree's path in the result, as a failed collection does (#583).
    #[test]
    fn a_collector_panic_names_the_kept_worktree() {
        let worktree = Path::new("state").join("worktrees").join("j-1");
        // A backend run that succeeded.
        let mut envelope: Envelope = serde_json::from_value(json!({
            "ok": true,
            "job": {
                "id": "j-1", "kind": "delegate", "state": "completed", "backend": "codex",
                "workspace": "/work", "resolved": {"sandbox": "workspace_write"}, "created_at": "2026-01-01T00:00:00Z"
            },
            "result": "the answer"
        }))
        .unwrap();
        let collected: Option<()> =
            collect_or_keep(&worktree, &mut envelope, |_| panic!("fixture panic"));
        assert!(collected.is_none());
        // The job did not complete: its work was not collected.
        assert!(!envelope.ok);
        assert_eq!(
            envelope.job.as_ref().map(|job| job.state),
            Some(secondo_core::JobState::Failed)
        );
        let error = envelope.error.as_ref().unwrap();
        assert_eq!(error.code, ErrorCode::Internal);
        assert!(error.message.contains("fixture panic"), "{}", error.message);
        let result = envelope.result.as_ref().unwrap();
        assert_eq!(result["answer"], "the answer");
        assert_eq!(result[KEPT_WORKTREE], worktree.display().to_string());
        let warning = envelope.warnings.last().unwrap();
        assert!(
            warning.starts_with(COLLECT_FAILED) && warning.contains("fixture panic"),
            "{warning}"
        );
        // A collection that only fails leaves the job as the backend
        // left it; the collector itself adds the warning.
        let mut envelope = Envelope::running(envelope.job.clone().unwrap());
        assert!(collect_or_keep(&worktree, &mut envelope, |_| Ok(())).is_some());
        assert!(
            collect_or_keep(&worktree, &mut envelope, |_| Err::<(), _>("no".to_string())).is_none()
        );
        assert!(envelope.ok && envelope.error.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_continuation_prompt_names_the_worktree_as_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let prompt = continue_prompt(&link, "t", None, &[]);
        let resolved = std::fs::canonicalize(&real).unwrap();
        assert!(
            prompt.contains(&format!(
                "your working directory is {},",
                resolved.display()
            )),
            "{prompt}"
        );
    }

    use super::*;

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A finished delegate job with its worktree still there, as its
    /// server left it: a repository, a state directory, and the job's plan.
    struct Left {
        _dir: tempfile::TempDir,
        repo: std::path::PathBuf,
        sup: Arc<secondo_core::Supervisor>,
        plan: CollectPlan,
        id: String,
        job_dir: std::path::PathBuf,
    }

    impl Left {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().join("work");
            std::fs::create_dir_all(&repo).unwrap();
            git_in(&repo, &["init", "-q", "-b", "main"]);
            git_in(&repo, &["config", "core.autocrlf", "false"]);
            std::fs::write(repo.join("a.txt"), "one\n").unwrap();
            git_in(&repo, &["add", "a.txt"]);
            git_in(&repo, &["commit", "-q", "-m", "first"]);
            let state = dir.path().join("state");
            let sup =
                secondo_core::Supervisor::open(secondo_core::SupervisorConfig::new(state.clone()))
                    .unwrap();
            let id = "j-left".to_string();
            let job_dir = sup.job_dir(&id).unwrap();
            let worktree = sup.worktree_dir(&id);
            std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
            let start = git::prepare_delegate(&repo, None, true, &job_dir, &worktree).unwrap();
            let envelope = Self::envelope(&id, &repo);
            let db = secondo_core::db::Db::open(&state.join("state.db")).unwrap();
            assert!(
                db.insert_job_within_limit(envelope.job.as_ref().unwrap(), sup.server_id(), 10, 1)
                    .unwrap()
            );
            db.finish(&envelope, 2).unwrap();
            Self {
                repo,
                sup,
                plan: CollectPlan {
                    start,
                    origin: None,
                    worktree_copy: Vec::new(),
                    worktree_subdir: None,
                },
                id,
                job_dir,
                _dir: dir,
            }
        }

        /// The job's result before anything is collected.
        fn envelope(id: &str, repo: &Path) -> Envelope {
            serde_json::from_value(json!({
                "ok": true,
                "job": {
                    "id": id, "kind": "delegate", "state": "completed", "backend": "codex",
                    "workspace": repo, "resolved": {"sandbox": "workspace_write"},
                    "created_at": "2026-01-01T00:00:00Z"
                },
                "result": {"answer": "done"}
            }))
            .unwrap()
        }

        fn worktree(&self) -> &Path {
            &self.plan.start.worktree
        }

        /// What collection must never write: the worktree's `HEAD`, the
        /// bytes of its index, and every ref that is not a job's own.
        fn untouchable(&self) -> (String, Vec<u8>, String) {
            (
                git_in(self.worktree(), &["rev-parse", "HEAD"]),
                std::fs::read(self.plan.start.git_dir.join("index")).unwrap(),
                self.other_refs(),
            )
        }

        /// Every ref that is not a job's own, with its commit.
        fn other_refs(&self) -> String {
            git_in(&self.repo, &["for-each-ref"])
                .lines()
                .filter(|line| !line.contains("refs/secondo/jobs/"))
                .collect::<Vec<_>>()
                .join("\n")
        }

        /// The job's own refs, with the commits they are at.
        fn job_refs(&self) -> Vec<String> {
            git_in(
                &self.repo,
                &[
                    "for-each-ref",
                    "--format=%(refname) %(objectname)",
                    "refs/secondo/jobs",
                ],
            )
            .lines()
            .map(str::to_string)
            .collect()
        }

        fn collect_until(&self, stop: Option<StopAfter>) -> (Option<Collection>, Envelope) {
            let mut envelope = Self::envelope(&self.id, &self.repo);
            let made = collect_until(
                &self.sup,
                &self.plan,
                &self.id,
                &self.job_dir,
                &mut envelope,
                CollectMode::Later,
                stop,
            )
            .unwrap();
            (made, envelope)
        }

        /// Collect, store the result and remove the worktree, as cleanup
        /// does once nothing stops it.
        fn finish(&self) -> Result<Envelope, String> {
            let (made, envelope) = self.collect_until(None);
            self.sup.store_envelope(&self.id, &envelope)?;
            remove_collected(
                &self.sup,
                &self.plan,
                &self.id,
                &self.job_dir,
                &made.unwrap(),
            )?;
            Ok(envelope)
        }

        /// Work in the worktree that only the index has, and work that
        /// only the files have.
        fn leave_staged_and_unstaged_work(&self) {
            let wt = self.worktree();
            std::fs::write(wt.join("a.txt"), "staged only\n").unwrap();
            git_in(wt, &["add", "a.txt"]);
            std::fs::write(wt.join("a.txt"), "then changed\n").unwrap();
            std::fs::write(wt.join("new.txt"), "untracked\n").unwrap();
        }
    }

    /// A collection that stops after any of its steps (the server died
    /// there) has written nothing the user owns, and the next attempt
    /// finishes it: the same attempt where one was recorded, never a
    /// second ref for the same worktree, and a ref that went missing is
    /// made again at the same commit (#583).
    #[test]
    fn a_collection_that_stops_at_any_step_is_finished_by_the_next() {
        for (stop, recorded, has_ref) in [
            (StopAfter::Capture, 0, false),
            (StopAfter::Intent, 1, false),
            (StopAfter::Ref, 1, true),
            (StopAfter::Saved, 1, true),
        ] {
            let left = Left::new();
            left.leave_staged_and_unstaged_work();
            let before = left.untouchable();
            let (made, _) = left.collect_until(Some(stop));
            assert!(made.is_none(), "{stop:?}");
            assert_eq!(left.untouchable(), before, "{stop:?}");
            assert_eq!(
                left.sup.collections(&left.id).unwrap().len(),
                recorded,
                "{stop:?}"
            );
            let refs = left.job_refs();
            assert_eq!(refs.len(), usize::from(has_ref), "{stop:?}");
            assert!(left.worktree().join("new.txt").exists(), "{stop:?}");
            // Nothing is stored, so nothing may be removed yet.
            assert!(
                left.sup
                    .collections(&left.id)
                    .unwrap()
                    .iter()
                    .all(|c| !c.done),
                "{stop:?}"
            );
            // A ref that is gone when the attempt is taken up again.
            if stop == StopAfter::Saved {
                let name = refs[0].split(' ').next().unwrap();
                git_in(&left.repo, &["update-ref", "-d", name]);
            }

            let envelope = left.finish().unwrap();
            assert!(!left.worktree().exists(), "{stop:?}");
            let result = envelope.result.as_ref().unwrap();
            assert_eq!(result[COLLECTION]["generation"], 1, "{stop:?}: {result}");
            let all = left.sup.collections(&left.id).unwrap();
            assert_eq!(all.len(), 1, "{stop:?}");
            assert!(all[0].done, "{stop:?}");
            let after = left.job_refs();
            assert_eq!(after.len(), 1, "{stop:?}: {after:?}");
            if has_ref {
                assert_eq!(after, refs, "{stop:?}");
            }
            let reference = result["ref"].as_str().unwrap();
            let commit = result["commit"].as_str().unwrap();
            assert_eq!(after[0], format!("{reference} {commit}"), "{stop:?}");
            assert_eq!(
                git_in(&left.repo, &["show", &format!("{commit}:new.txt")]),
                "untracked"
            );
            assert_eq!(
                git_in(&left.repo, &["show", &format!("{commit}:a.txt")]),
                "then changed"
            );
            // What only the index had is kept beside the result.
            let source = result["recovery"]["source"].as_str().unwrap();
            assert_eq!(
                git_in(&left.repo, &["show", &format!("{source}^2:a.txt")]),
                "staged only",
                "{stop:?}"
            );
            // Only refs of the job's own were written.
            assert_eq!(left.other_refs(), before.2, "{stop:?}");
        }
    }

    /// The copy in the job's directory brings a result back after its ref
    /// and its objects are gone from the repository (#583).
    #[test]
    fn the_recovery_pack_restores_a_result_whose_ref_is_gone() {
        let left = Left::new();
        left.leave_staged_and_unstaged_work();
        let envelope = left.finish().unwrap();
        let result = envelope.result.as_ref().unwrap();
        let (commit, source) = (
            result["commit"].as_str().unwrap(),
            result["recovery"]["source"].as_str().unwrap(),
        );
        git_in(
            &left.repo,
            &["update-ref", "-d", result["ref"].as_str().unwrap()],
        );
        git_in(&left.repo, &["gc", "-q", "--prune=now"]);
        let gone = |id: &str| {
            !std::process::Command::new("git")
                .args(["cat-file", "-e", id])
                .current_dir(&left.repo)
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(gone(commit) && gone(source));
        let pack = std::fs::File::open(result["recovery"]["pack"].as_str().unwrap()).unwrap();
        let status = std::process::Command::new("git")
            .args(["unpack-objects", "-q"])
            .current_dir(&left.repo)
            .stdin(pack)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            git_in(&left.repo, &["show", &format!("{commit}:new.txt")]),
            "untracked"
        );
        assert_eq!(
            git_in(&left.repo, &["show", &format!("{source}^2:a.txt")]),
            "staged only"
        );
    }

    /// A removal that stopped after moving the worktree aside leaves it
    /// where the next attempt finds it: it is put back, compared with what
    /// was collected, and only then removed (#583).
    #[test]
    fn a_removal_that_stopped_midway_is_taken_up_again() {
        let left = Left::new();
        left.leave_staged_and_unstaged_work();
        let (made, envelope) = left.collect_until(None);
        left.sup.store_envelope(&left.id, &envelope).unwrap();
        let holding = left.job_dir.join(HOLDING);
        std::fs::rename(left.worktree(), &holding).unwrap();
        // A change made while it was there is not removed with it.
        std::fs::write(holding.join("late.txt"), "written during removal\n").unwrap();
        let stale = remove_collected(
            &left.sup,
            &left.plan,
            &left.id,
            &left.job_dir,
            &made.unwrap(),
        );
        assert!(stale.is_err(), "{stale:?}");
        let envelope = left.finish().unwrap();
        assert!(!left.worktree().exists() && !holding.exists());
        let result = envelope.result.as_ref().unwrap();
        assert_eq!(result[COLLECTION]["generation"], 2, "{result}");
        assert_eq!(
            git_in(
                &left.repo,
                &[
                    "show",
                    &format!("{}:late.txt", result["commit"].as_str().unwrap())
                ]
            ),
            "written during removal"
        );
    }

    /// Anything done in the worktree after it was collected keeps it from
    /// being removed, whether it shows in the files, only in the index or
    /// only in `HEAD`; the next collection is a new one, on a new ref, and
    /// the earlier one stays as it was (#583).
    #[test]
    fn a_worktree_edited_after_collection_is_kept_and_collected_again() {
        type Edit = fn(&Path);
        let edits: [(&str, Edit); 4] = [
            ("a file", |wt| {
                std::fs::write(wt.join("new.txt"), "edited later\n").unwrap()
            }),
            // The same files, staged differently.
            ("the index", |wt| {
                git_in(wt, &["add", "a.txt"]);
            }),
            // The same files and index entries for them, on another commit.
            ("HEAD", |wt| {
                git_in(wt, &["commit", "-q", "--allow-empty", "-m", "later"]);
            }),
            ("a file put back", |wt| {
                std::fs::write(wt.join("extra.txt"), "x\n").unwrap();
            }),
        ];
        for (what, edit) in edits {
            let left = Left::new();
            left.leave_staged_and_unstaged_work();
            let (made, first) = left.collect_until(None);
            left.sup.store_envelope(&left.id, &first).unwrap();
            let first_refs = left.job_refs();
            edit(left.worktree());
            let before = left.untouchable();
            let kept = remove_collected(
                &left.sup,
                &left.plan,
                &left.id,
                &left.job_dir,
                &made.unwrap(),
            );
            assert!(kept.is_err(), "{what}: removed");
            assert!(left.worktree().join("new.txt").exists(), "{what}");
            assert_eq!(left.untouchable(), before, "{what}");

            let second = left.finish().unwrap();
            assert!(!left.worktree().exists(), "{what}");
            let (first, second) = (first.result.unwrap(), second.result.unwrap());
            assert_eq!(second[COLLECTION]["generation"], 2, "{what}: {second}");
            assert_ne!(second["ref"], first["ref"], "{what}");
            assert_ne!(
                second[COLLECTION]["nonce"], first[COLLECTION]["nonce"],
                "{what}"
            );
            let refs = left.job_refs();
            assert_eq!(refs.len(), 2, "{what}: {refs:?}");
            assert!(refs.contains(&first_refs[0]), "{what}: {refs:?}");
        }
    }

    /// A server that collected before another one did cannot store its
    /// result over the later one, nor remove the worktree (#583).
    #[test]
    fn a_stale_collection_can_neither_publish_nor_remove() {
        let left = Left::new();
        left.leave_staged_and_unstaged_work();
        let (stale, stale_envelope) = left.collect_until(None);
        std::fs::write(left.worktree().join("new.txt"), "changed since\n").unwrap();
        let (current, envelope) = left.collect_until(None);
        assert_eq!(current.as_ref().unwrap().generation, 2);
        let refused = left.sup.store_envelope(&left.id, &stale_envelope);
        assert!(refused.is_err(), "the stale result was stored");
        left.sup.store_envelope(&left.id, &envelope).unwrap();
        let removed = remove_collected(
            &left.sup,
            &left.plan,
            &left.id,
            &left.job_dir,
            &stale.unwrap(),
        );
        assert!(removed.is_err() && left.worktree().exists(), "{removed:?}");
        remove_collected(
            &left.sup,
            &left.plan,
            &left.id,
            &left.job_dir,
            &current.unwrap(),
        )
        .unwrap();
        assert!(!left.worktree().exists());
    }

    /// A worktree is removed only with a copy of its work that does not
    /// depend on the ref: without the pack, or with the ref moved, it
    /// stays (#583).
    #[test]
    fn a_worktree_stays_without_its_ref_or_its_recovery_pack() {
        let left = Left::new();
        left.leave_staged_and_unstaged_work();
        let (made, envelope) = left.collect_until(None);
        let made = made.unwrap();
        left.sup.store_envelope(&left.id, &envelope).unwrap();
        let result = envelope.result.as_ref().unwrap();
        let remove = || remove_collected(&left.sup, &left.plan, &left.id, &left.job_dir, &made);

        let pack = Path::new(result["recovery"]["pack"].as_str().unwrap());
        let aside = pack.with_extension("aside");
        std::fs::rename(pack, &aside).unwrap();
        assert!(remove().is_err() && left.worktree().exists());
        std::fs::rename(&aside, pack).unwrap();

        let (reference, commit) = (
            result["ref"].as_str().unwrap(),
            result["commit"].as_str().unwrap(),
        );
        git_in(&left.repo, &["update-ref", reference, "main"]);
        assert!(remove().is_err() && left.worktree().exists());
        // The moved ref is not moved back by a new attempt: it takes
        // another name.
        let again = left.finish().unwrap();
        let again = again.result.as_ref().unwrap();
        assert_ne!(again["ref"], result["ref"]);
        let tree = |commit: &str| git_in(&left.repo, &["rev-parse", &format!("{commit}^{{tree}}")]);
        assert_eq!(tree(again["commit"].as_str().unwrap()), tree(commit));
        assert_eq!(
            git_in(&left.repo, &["rev-parse", reference]),
            git_in(&left.repo, &["rev-parse", "main"])
        );
        assert!(!left.worktree().exists());
    }

    /// The apply step brings in files outside the directory it runs in.
    #[cfg(unix)]
    #[test]
    fn take_apply_from_a_subdirectory_applies_every_file() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(repo)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        // Would make a diff run from pkg/ leave out the root file.
        git(&["config", "diff.relative", "true"]);
        git(&["config", "diff.noprefix", "true"]);
        git(&["config", "color.ui", "always"]);
        git(&["config", "diff.context", "0"]);
        std::fs::create_dir(repo.join("pkg")).unwrap();
        std::fs::write(repo.join("README.md"), "# mono\n").unwrap();
        std::fs::write(repo.join("pkg/mod.py"), "before = 0\nx = 1\nafter = 3\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "init"]);
        let base = git(&["rev-parse", "HEAD"]);
        git(&["switch", "-qc", "secondo/j-1"]);
        std::fs::write(repo.join("README.md"), "# mono\nmore\n").unwrap();
        std::fs::write(repo.join("pkg/mod.py"), "before = 0\nx = 2\nafter = 3\n").unwrap();
        git(&["commit", "-qam", "change"]);
        git(&["switch", "-q", "main"]);
        let start = DelegateStart {
            repo_root: repo.to_path_buf(),
            base,
            worktree: repo.join("wt"),
            git_dir: repo.join(".git"),
            includes_uncommitted: true,
            copied: vec![],
            copied_blobs: vec![],
            copied_links: vec![],
            copied_lf_digests: vec![],
        };
        let commit = git(&["rev-parse", "secondo/j-1"]);
        let apply = &take_steps(&start, &commit)[0];
        let out = std::process::Command::new("sh")
            .args(["-c", apply])
            .current_dir(repo.join("pkg"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            std::fs::read_to_string(repo.join("README.md")).unwrap(),
            "# mono\nmore\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("pkg/mod.py")).unwrap(),
            "before = 0\nx = 2\nafter = 3\n"
        );
    }

    #[test]
    fn read_only_and_unallowed_full_access_are_refused() {
        let config = Config::default();
        assert_eq!(
            write_mode(&config, None).unwrap(),
            (Write::Workspace, false)
        );
        assert_eq!(
            write_mode(&config, Some(SandboxMode::Inherit)).unwrap(),
            (Write::None, true)
        );
        assert!(write_mode(&config, Some(SandboxMode::ReadOnly)).is_err());
        let full = write_mode(&config, Some(SandboxMode::Full)).unwrap_err();
        assert!(
            full.message.contains("allow_full_access") && full.message.contains("ask the user"),
            "{}",
            full.message
        );
    }
}
