//! `secondo_delegate`: the other agent does a task in a temporary git
//! worktree. Its work is committed to a branch and returned as a diff;
//! nothing is applied to the caller's tree.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use schemars::JsonSchema;
use secondo_backends::BackendKind;
use secondo_backends::ask::{AskRequest, Write, ask_job};
use secondo_core::git::{self, DelegateStart};
use secondo_core::{Envelope, ErrorCode, ErrorInfo, JobRequest};
use serde::Deserialize;
use serde_json::{Value, json};
use tower_mcp::extract::Context;

use crate::config::{Config, Verb};
use crate::serve::{
    App, DEFAULT_TIMEOUT_SECONDS, SandboxMode, Unknown, check_extra_args, choose_backend,
    progress_reporter, refuse_inside_job, refuse_unknown, resolve_workspace, wait_duration,
};

/// Arguments of `secondo_delegate`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub struct DelegateInput {
    /// The task, such as "add a test for the empty input case".
    pub task: String,
    /// `claude` or `codex`. Defaults to the provider that is not the host.
    #[serde(default)]
    pub backend: Option<BackendKind>,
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
    /// default 120).
    #[serde(default)]
    pub wait_seconds: Option<u64>,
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
            "sandbox `full` needs `allow_full_access = true` in the user config file",
        )),
        SandboxMode::ReadOnly => Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "a delegate job writes; for a read-only answer call secondo_ask",
        )),
    }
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
    refuse_unknown(&input.unknown, "", "")?;
    refuse_inside_job(app)?;
    if input.task.trim().is_empty() {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`task` is empty",
        ));
    }
    let sup = Arc::clone(app.supervisor()?);
    let workspace = resolve_workspace(input.workspace.as_deref(), &app.default_workspace)?;
    let config = app.config(&workspace)?;
    let extra_args = check_extra_args(&config, input.extra_args)?;
    let (write, inherit_sandbox) = write_mode(&config, input.sandbox)?;
    let host = ctx.client_info().map(|i| i.name);
    let (backend, program) = choose_backend(
        input.backend.or(config.backend(Verb::Delegate)),
        host.as_deref(),
        &app.probe,
    )?;
    if write == Write::Workspace && !inherit_sandbox {
        check_sandbox_version(backend, &program).await?;
    }
    let defaults = config.backend_defaults(Verb::Delegate, backend);
    let mut copy_paths = config.worktree_copy();
    for p in input.worktree_copy.unwrap_or_default() {
        if !copy_paths.contains(&p) {
            copy_paths.push(p);
        }
    }
    let (copy, missing) = git::check_worktree_copy(&workspace, &copy_paths)?;
    let packed = crate::context::pack(
        &sup,
        &workspace,
        input.context_paths.as_deref(),
        input.from_job.as_deref(),
    )?;

    let id = sup.new_job_id();
    let dir = sup.job_dir(&id)?;
    let worktree = sup.worktree_dir(&id);
    let start = {
        let (ws, base, d, wt) = (
            workspace.clone(),
            input.base.clone(),
            dir.clone(),
            worktree.clone(),
        );
        let include = input.include_uncommitted.unwrap_or(true);
        tokio::task::spawn_blocking(move || {
            let mut start = git::prepare_delegate(&ws, base.as_deref(), include, &d, &wt)?;
            let (copied, warnings) = git::copy_ignored(&start, &copy);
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
    let job = ask_job(AskRequest {
        protect,
        write_root,
        backend,
        program,
        workspace: cwd.unwrap_or_else(|| start.worktree.clone()),
        prompt: prompt(
            &input.task,
            packed.with_context(input.context.as_deref()).as_deref(),
        ),
        resume: None,
        warnings: packed
            .warnings
            .into_iter()
            .chain(
                missing
                    .iter()
                    .map(|p| format!("worktree_copy `{p}` does not exist")),
            )
            .chain(copy_warnings)
            .collect(),
        model: input.model.or(defaults.model),
        effort: input.effort.or(defaults.effort),
        profile: input.profile.or(defaults.profile),
        codex_home: app.probe.codex_home.clone(),
        cli_version: None,
        structured: None,
        persist_session: false,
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
    let branch = format!("secondo/{id}");
    let collect_start = start.clone();
    let diff_path = dir.join("diff.patch");
    let job_id = id.clone();
    let after_run = Box::new(move |envelope: &mut Envelope| {
        if let Some(job_dir) = diff_path.parent() {
            record_commands(backend, job_dir, &job_id, envelope);
        }
        collect(&collect_start, &branch, &job_id, &diff_path, envelope);
    }) as secondo_core::AfterRun;
    let (root, wt) = (start.repo_root.clone(), start.worktree.clone());
    let on_finish = Box::new(move || git::remove_worktree(&root, &wt)) as secondo_core::OnFinish;
    let info = sup.start(JobRequest {
        id: Some(id.clone()),
        kind: "delegate".to_string(),
        backend: backend.program().to_string(),
        workspace: std::fs::canonicalize(&workspace).unwrap_or(workspace),
        resolved: job.resolved,
        spec: job.spec,
        timeout,
        parser: job.parser,
        on_finish: Some(on_finish),
        host_session: crate::serve::host_session(ctx),
        after_run: Some(after_run),
    });
    let info = match info {
        Ok(info) => info,
        Err(e) => {
            if sup.record(&id).is_err() {
                let _ = std::fs::remove_dir_all(&dir);
            }
            return Err(e);
        }
    };
    sup.wait(
        &info.id,
        wait_duration(input.wait_seconds.or(config.wait_seconds(Verb::Delegate))),
        progress_reporter(ctx),
    )
    .await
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
            std::io::BufReader::new(f).lines().map_while(Result::ok),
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

fn collect(
    start: &DelegateStart,
    branch: &str,
    job_id: &str,
    diff_path: &Path,
    envelope: &mut Envelope,
) {
    let message = format!("secondo delegate {job_id}");
    let fields = match git::collect_delegate(start, branch, &message, diff_path) {
        Ok(changes) => {
            if !changes.removed_git_entries.is_empty() {
                envelope.warnings.push(format!(
                    "removed .git entries the run created inside the worktree, which secondo \
                     does not collect: {}",
                    changes.removed_git_entries.join(", ")
                ));
            }
            if !changes.removed_symlinks.is_empty() {
                envelope.warnings.push(format!(
                    "left out symlink changes that could point outside the repository, or \
                     make an existing link do so; these paths keep their base version: {}",
                    changes.removed_symlinks.join(", ")
                ));
            }
            if changes.squashed {
                envelope.warnings.push(
                    "the run's own commits changed symlinks, so the result branch holds one \
                     commit with the checked tree instead of them"
                        .to_string(),
                );
            }
            let take = changes.branch.as_ref().map(|b| take_steps(start, b));
            json!({
                "branch": changes.branch,
                "commit": changes.head,
                "base": start.base,
                // The git directory that holds the branch, for cleanup: the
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
                "diff": changes.branch.as_ref().map(|_| format!("secondo://jobs/{job_id}/diff")),
                "take": take,
            })
        }
        Err(e) => {
            envelope
                .warnings
                .push(format!("could not collect the changes: {}", e.message));
            return;
        }
    };
    let result = envelope.result.get_or_insert_with(|| json!({}));
    if !result.is_object() {
        *result = json!({ "answer": result.clone() });
    }
    if let (Some(obj), Value::Object(add)) = (result.as_object_mut(), fields) {
        obj.extend(add);
    }
}

/// How to bring the change into the caller's tree.
fn take_steps(start: &DelegateStart, branch: &str) -> Vec<String> {
    let base = &start.base;
    if start.includes_uncommitted {
        vec![
            format!("git diff --binary {base} {branch} | git apply"),
            "The branch starts from a snapshot of your uncommitted changes, so apply it to a tree that still has them.".to_string(),
        ]
    } else {
        vec![
            format!("git cherry-pick {base}..{branch}"),
            format!("git diff --binary {base} {branch} | git apply"),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            full.message.contains("allow_full_access"),
            "{}",
            full.message
        );
    }
}
