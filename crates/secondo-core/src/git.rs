//! Git targets for review and challenge: a snapshot commit, a detached
//! worktree of it, and the diff as a file.
//!
//! Nothing here changes the caller's working tree, index or refs. The
//! snapshot of uncommitted work is a commit built from a copy of the index,
//! and the worktree's metadata under `.git/worktrees` is the only thing
//! added to the repository; it is removed with the worktree.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::envelope::{ErrorCode, ErrorInfo};

/// Default limit on the diff handed to a reviewer.
pub const DEFAULT_MAX_DIFF_BYTES: u64 = 1024 * 1024;

/// What to review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    /// Uncommitted changes, staged or not, plus untracked files.
    WorkingTree,
    /// Staged changes only.
    Staged,
    /// The current branch against `base`, from their merge base.
    Branch,
    /// One commit.
    Commit,
}

/// A git target with its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Uncommitted changes plus untracked files.
    WorkingTree,
    /// Staged changes.
    Staged,
    /// `HEAD` against `base`.
    Branch {
        /// The base ref.
        base: String,
    },
    /// One commit.
    Commit {
        /// The commit.
        rev: String,
    },
}

impl Target {
    /// A short description for prompts and results.
    /// The `nothing_to_review` message.
    pub fn nothing_message(&self) -> String {
        match self {
            Target::WorkingTree => "there are no uncommitted changes".to_string(),
            Target::Staged => "there are no staged changes".to_string(),
            Target::Branch { base } => format!("the current branch has no changes against {base}"),
            Target::Commit { rev } => format!("commit {rev} has no changes"),
        }
    }

    /// The target in words.
    pub fn describe(&self) -> String {
        match self {
            Target::WorkingTree => "uncommitted changes, including untracked files".to_string(),
            Target::Staged => "staged changes".to_string(),
            Target::Branch { base } => format!("the current branch against {base}"),
            Target::Commit { rev } => format!("commit {rev}"),
        }
    }
}

/// The diff input Secondo prepared for a review or challenge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Coverage {
    /// Files whose changes are in the diff. When it was cut, the last one
    /// may be in it only in part.
    pub files_reviewed: Vec<String>,
    /// Changed files left out, with the reason.
    pub files_skipped: Vec<SkippedFile>,
    /// Whether the diff was cut at `max_diff_bytes`.
    pub truncated: bool,
    /// Size of the full diff in bytes.
    pub diff_bytes: u64,
}

impl Coverage {
    /// Changed files left out of the review on purpose (binary, symlink,
    /// submodule), each as `path (reason)`. Files cut by the size limit
    /// are readable and listed by [`Coverage::readable_files`] instead.
    pub fn skipped_files(&self) -> Vec<String> {
        self.files_skipped
            .iter()
            .filter(|s| s.reason != "size_limit")
            .map(|s| format!("{} ({})", s.path, s.reason))
            .collect()
    }

    /// The changed files a reviewer can read: those in the diff, then
    /// those the size limit cut out of it.
    pub fn readable_files(&self) -> Vec<String> {
        let mut files = self.files_reviewed.clone();
        files.extend(
            self.files_skipped
                .iter()
                .filter(|s| s.reason == "size_limit")
                .map(|s| s.path.clone()),
        );
        files
    }
}

/// A changed file that was not reviewed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SkippedFile {
    /// Path relative to the repository root.
    pub path: String,
    /// `binary`, `symlink`, `submodule`, or `size_limit` for a file the
    /// diff was cut before.
    pub reason: String,
}

/// A prepared target.
#[derive(Debug, Clone)]
pub struct Prepared {
    /// The repository root.
    pub repo_root: PathBuf,
    /// The snapshot commit the worktree is checked out at.
    pub snapshot: String,
    /// What the diff is taken against: a commit, or the empty tree.
    pub base: String,
    /// The detached worktree.
    pub worktree: PathBuf,
    /// The diff file.
    pub diff_path: PathBuf,
    /// What the diff covers.
    pub coverage: Coverage,
}

/// Run git in `dir` without a shell. Returns stdout, or stderr as the error.
/// `core.hooksPath` for secondo's own git commands: a path that holds no
/// hooks, so `worktree add`, the result commit and ref updates run none of
/// the repository's hooks (post-checkout, post-commit,
/// reference-transaction). `/dev/null` is a file, so nothing can sit under
/// it; Windows has no such path, so a directory name that is never created.
fn no_hooks_path() -> String {
    if cfg!(windows) {
        std::env::temp_dir()
            .join("secondo-no-hooks-never-created")
            .display()
            .to_string()
    } else {
        "/dev/null".to_string()
    }
}

/// How long one git command may run before secondo kills it.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Variables git exports to hooks and its own subcommands that point git
/// at another repository or index. A server started from inside a git
/// hook or `git rebase -x` inherits them; secondo's git commands and its
/// backends must see only the workspace's repository, so they are removed,
/// and secondo sets them itself where it needs to. Config the user chose
/// (`GIT_CONFIG_GLOBAL`, `GIT_CONFIG_COUNT` and so on) is kept.
pub(crate) const SCRUBBED_GIT_ENV: [&str; 9] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_CONFIG_PARAMETERS",
];

/// A git command for secondo's own use, run in `dir`: inherited repository
/// variables removed, no hooks, no fsmonitor, no optional locks (a read
/// such as `git status` takes no index lock it could leave behind), no
/// terminal prompt, no stdin. Run it with [`run_git`].
pub fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-c")
        .arg(format!("core.hooksPath={}", no_hooks_path()))
        .args(["-c", "core.fsmonitor=false"])
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null());
    for name in SCRUBBED_GIT_ENV {
        cmd.env_remove(name);
    }
    // Its own process group, so a timeout stops the children git starts
    // (the checkout of `worktree add`, filters) as well.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    cmd
}

/// Run a git command, stopping it after `timeout`: on Unix SIGTERM to its
/// process group, so git can remove its lock files, then SIGKILL after a
/// grace period. Stdout and stderr are captured unless the command
/// already redirects them.
pub fn run_git(cmd: Command, timeout: Duration) -> Result<std::process::Output, String> {
    run_git_input(cmd, timeout, None)
}

/// Explicit diff attributes for a list of NUL-delimited paths. Unspecified
/// attributes are omitted.
pub fn diff_attributes(
    dir: &Path,
    paths: &[u8],
    timeout: Duration,
) -> Option<HashMap<Vec<u8>, Vec<u8>>> {
    let mut cmd = git_command(dir);
    cmd.args(["check-attr", "-z", "--stdin", "diff"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let output = run_git_input(cmd, timeout, Some(paths.to_vec()))
        .ok()
        .filter(|output| output.status.success())?;
    let mut fields = output.stdout.split(|&byte| byte == 0);
    let mut attributes = HashMap::new();
    while let (Some(path), Some(b"diff"), Some(value)) =
        (fields.next(), fields.next(), fields.next())
    {
        if value != b"unspecified" {
            attributes.insert(path.to_vec(), value.to_vec());
        }
    }
    Some(attributes)
}

/// [`run_git`], writing `input` to the command's stdin when given.
fn run_git_input(
    mut cmd: Command,
    timeout: Duration,
    input: Option<Vec<u8>>,
) -> Result<std::process::Output, String> {
    use std::io::{Read, Write};
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd.spawn().map_err(|e| format!("could not run git: {e}"))?;
    if let (Some(input), Some(mut pipe)) = (input, child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = reader(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = reader(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() >= deadline => {
                stop(&mut child);
                let args: Vec<String> = cmd
                    .get_args()
                    .map(|a| a.to_string_lossy().into_owned())
                    .filter(|a| !a.starts_with("core.") && a != "-c")
                    .collect();
                return Err(format!(
                    "git {} did not finish within {} s and was stopped",
                    args.join(" "),
                    timeout.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(format!("could not wait for git: {e}")),
        }
    };
    // The deadline covers reading the output too: a process git started,
    // such as a checkout filter, can keep the pipes open after git exits
    // (#350). Past it, and a short grace for the last bytes, what is left
    // of git's process group is killed and the call fails. The reader
    // threads end once the pipes close; a process that left the group (or
    // any on Windows) can keep them, and the pipe, until it exits. Like
    // `stop`, this signals the group by number, which could have been
    // reused once git was reaped.
    let drain_deadline = deadline.max(std::time::Instant::now()) + Duration::from_millis(500);
    while !(out.is_finished() && err.is_finished()) {
        if std::time::Instant::now() >= drain_deadline {
            kill_group_of(&child);
            return Err(format!(
                "git's output was still open {} s after it started, so the processes left \
                 in its group were stopped",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(std::process::Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

/// SIGKILL the process group git led, for what it left running.
fn kill_group_of(child: &std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id()) {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    #[cfg(not(unix))]
    let _ = child;
}

/// Stop a git process that ran too long, with its children.
fn stop(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id()) {
        use nix::sys::signal::{Signal, killpg};
        let group = nix::unistd::Pid::from_raw(pid);
        let _ = killpg(group, Signal::SIGTERM);
        let grace = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < grace {
            if matches!(child.try_wait(), Ok(Some(_))) {
                // git is gone; its children may not be.
                let _ = killpg(group, Signal::SIGKILL);
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = killpg(group, Signal::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// [`git`] with stdout as bytes, for paths that need not be UTF-8.
fn git_raw(
    dir: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    input: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let mut cmd = git_command(dir);
    cmd.args(args)
        .envs(envs.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_git_input(cmd, GIT_TIMEOUT, input.map(<[u8]>::to_vec))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

fn git(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String, String> {
    let mut cmd = git_command(dir);
    cmd.args(args)
        .envs(envs.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_git(cmd, GIT_TIMEOUT)?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("git {} failed", args.join(" "))
        } else {
            stderr
        })
    }
}

fn git_line(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String, String> {
    git(dir, args, envs).map(|s| s.trim().to_string())
}

fn git_path(dir: &Path, args: &[&str]) -> Result<PathBuf, String> {
    let out = git_raw(dir, args, &[], None)?;
    Ok(path_from_git_line(&out))
}

/// Decode a single path printed by Git, preserving whitespace in its name.
pub fn path_from_git_line(line: &[u8]) -> PathBuf {
    let path = line.strip_suffix(b"\n").unwrap_or(line);
    #[cfg(windows)]
    let path = path.strip_suffix(b"\r").unwrap_or(path);
    path_from_bytes(path)
}

fn internal(message: String) -> ErrorInfo {
    ErrorInfo::new(ErrorCode::Internal, message)
}

/// The caller's git data a job in linked worktree `worktree` must not
/// change: the repository's whole common git directory, which holds the
/// caller's refs, `HEAD`, index, config and every worktree's state, the
/// job's own included. Empty when `worktree` is not a linked worktree. The
/// directory exists, so the Linux sandbox creates no placeholder for it.
pub fn protected_git_paths(worktree: &Path) -> Vec<PathBuf> {
    let Ok(common) = git_path(
        worktree,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ) else {
        return Vec::new();
    };
    let Ok(own) = git_path(
        worktree,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    ) else {
        return Vec::new();
    };
    if common == own {
        return Vec::new();
    }
    // The whole common dir: a write deny cannot be narrowed by an allow,
    // and listing its entries misses files created later (packed-refs,
    // FETCH_HEAD, a new ref directory). The backend then cannot stage or
    // commit in the worktree either; secondo stages and commits the
    // result itself.
    vec![common]
}

/// Whether two paths hold the same entry, without following links: two
/// links with the same target, or two regular files with the same bytes
/// (sizes compared first).
fn same_entry(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) else {
        return false;
    };
    if ma.file_type().is_symlink() && mb.file_type().is_symlink() {
        return std::fs::read_link(a).ok() == std::fs::read_link(b).ok();
    }
    if !(ma.is_file() && mb.is_file()) || ma.len() != mb.len() {
        return false;
    }
    same_bytes(a, b).unwrap_or(false)
}

/// Compare two files in chunks.
fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let (mut fa, mut fb) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    let (mut ba, mut bb) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let n = fa.read(&mut ba)?;
        if n == 0 {
            return Ok(fb.read(&mut bb[..1])? == 0);
        }
        fb.read_exact(&mut bb[..n])?;
        if ba[..n] != bb[..n] {
            return Ok(false);
        }
    }
}

/// The repository root of `workspace`.
pub fn repo_root(workspace: &Path) -> Result<PathBuf, ErrorInfo> {
    git_path(workspace, &["rev-parse", "--show-toplevel"]).map_err(|_| {
        // No next_step: a challenge of files needs paths only the
        // caller knows.
        let bare = git_line(workspace, &["rev-parse", "--is-bare-repository"], &[])
            .is_ok_and(|b| b == "true");
        let what = if bare {
            "is a bare repository, with no working tree"
        } else {
            "is not inside a git repository"
        };
        ErrorInfo::new(
            ErrorCode::NotARepository,
            format!(
                "{} {what}; for files outside git, use secondo_challenge with subject.paths",
                workspace.display()
            ),
        )
    })
}

/// The canonical common git directory of the repository at `root`.
pub fn common_dir(root: &Path) -> Option<PathBuf> {
    let dir = git_path(root, &["rev-parse", "--git-common-dir"]).ok()?;
    std::fs::canonicalize(root.join(dir)).ok()
}

pub fn resolve_commit(root: &Path, rev: &str) -> Option<String> {
    git_line(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
        &[],
    )
    .ok()
    .filter(|s| !s.is_empty())
}

/// True only when Git explicitly reports that the recorded object is missing.
pub(crate) fn commit_is_missing(workspace: &Path, git_dir: Option<&Path>, commit: &str) -> bool {
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return false;
    }
    // A checkout can still resolve objects after its Git directory moves.
    let git_dir = git_dir.filter(|path| path.is_dir());
    let mut cmd = git_command(git_dir.unwrap_or(workspace));
    if git_dir.is_some() {
        cmd.args(["--git-dir", "."]);
    }
    cmd.args(["cat-file", "--batch-check"])
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    run_git_input(
        cmd,
        Duration::from_secs(2),
        Some(format!("{commit}\n").into_bytes()),
    )
    .is_ok_and(|output| {
        output.status.success()
            && output.stderr.is_empty()
            && String::from_utf8_lossy(&output.stdout).trim() == format!("{commit} missing")
    })
}

/// Whether both revisions resolve to the same tree.
pub fn same_tree(root: &Path, left: &str, right: &str) -> bool {
    let left = format!("{left}^{{tree}}");
    let right = format!("{right}^{{tree}}");
    git(
        root,
        &[
            "rev-parse",
            "--revs-only",
            "--end-of-options",
            &left,
            &right,
        ],
        &[],
    )
    .is_ok_and(|out| {
        let mut trees = out.lines();
        matches!(
            (trees.next(), trees.next(), trees.next()),
            (Some(left), Some(right), None) if left == right
        )
    })
}

fn empty_tree(root: &Path) -> Result<String, String> {
    // `git mktree` with empty input prints the empty tree for the
    // repository's hash algorithm, SHA-1 or SHA-256.
    let mut cmd = git_command(root);
    cmd.arg("mktree")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_git(cmd, GIT_TIMEOUT)?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

const SNAPSHOT_IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "secondo"),
    ("GIT_AUTHOR_EMAIL", "secondo@localhost"),
    ("GIT_COMMITTER_NAME", "secondo"),
    ("GIT_COMMITTER_EMAIL", "secondo@localhost"),
];

/// A commit of the caller's index (and, with `all`, every change and
/// untracked file), built from a copy of the index.
fn snapshot_commit(
    root: &Path,
    head: Option<&str>,
    scratch: &Path,
    all: bool,
) -> Result<String, String> {
    let index = git_path(root, &["rev-parse", "--git-path", "index"])?;
    let index = if index.is_absolute() {
        index
    } else {
        root.join(index)
    };
    let tmp_index = scratch.join("snapshot.index");
    if index.is_file() {
        copy_index(&index, &tmp_index).map_err(|e| format!("could not copy the index: {e}"))?;
    }
    let tmp = tmp_index.display().to_string();
    let env = [("GIT_INDEX_FILE", tmp.as_str())];
    if all {
        stage_working_tree(root, &env)?;
    }
    let tree = git_line(root, &["write-tree"], &env)?;
    let mut args = vec!["commit-tree", tree.as_str(), "-m", "secondo snapshot"];
    if let Some(head) = head {
        args.extend(["-p", head]);
    }
    let commit = git_line(root, &args, &SNAPSHOT_IDENTITY)?;
    let _ = std::fs::remove_file(&tmp_index);
    Ok(commit)
}

/// Copy an index file with its modification time. git trusts an entry
/// whose stat matches only when it is older than the index file itself;
/// a copy with a new time would make a same-size edit from the second of
/// the last index write look clean, and leave it out of the snapshot.
/// The time and bytes come from one open file, so an index git replaces
/// meanwhile cannot pair old entries with a newer time; the copy is a new
/// file, writable whatever the original's mode.
fn copy_index(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut src = std::fs::File::open(from)?;
    let modified = src.metadata()?.modified()?;
    let mut dst = std::fs::File::create(to)?;
    std::io::copy(&mut src, &mut dst)?;
    dst.set_modified(modified)
}

/// Prepare a target: snapshot, diff file and coverage, and a detached
/// worktree at `worktree`. `scratch` is the job directory.
pub fn prepare(
    workspace: &Path,
    target: &Target,
    scratch: &Path,
    worktree: &Path,
    max_diff_bytes: u64,
) -> Result<Prepared, ErrorInfo> {
    let root = repo_root(workspace)?;
    let head = resolve_commit(&root, "HEAD");
    let missing = |what: &str, rev: &str| {
        ErrorInfo::new(
            ErrorCode::InvalidArgument,
            format!(
                "{what} `{rev}` does not name a commit in {}",
                root.display()
            ),
        )
    };

    let (from, snapshot) = match target {
        Target::WorkingTree | Target::Staged => {
            let snapshot = snapshot_commit(
                &root,
                head.as_deref(),
                scratch,
                *target == Target::WorkingTree,
            )
            .map_err(|e| internal(format!("could not snapshot the changes: {e}")))?;
            let from = match &head {
                Some(h) => h.clone(),
                None => empty_tree(&root).map_err(internal)?,
            };
            (from, snapshot)
        }
        Target::Branch { base } => {
            let base_commit = resolve_commit(&root, base).ok_or_else(|| missing("base", base))?;
            let head = head.clone().ok_or_else(|| missing("HEAD", "HEAD"))?;
            let merge_base =
                git_line(&root, &["merge-base", &base_commit, &head], &[]).map_err(|e| {
                    ErrorInfo::new(
                        ErrorCode::InvalidArgument,
                        format!("`{base}` and HEAD share no history: {e}"),
                    )
                })?;
            (merge_base, head)
        }
        Target::Commit { rev } => {
            let commit = resolve_commit(&root, rev).ok_or_else(|| missing("commit", rev))?;
            let parent = match resolve_commit(&root, &format!("{commit}^")) {
                Some(p) => p,
                None => empty_tree(&root).map_err(internal)?,
            };
            (parent, commit)
        }
    };

    let (raw, numstat) = changed_files(&root, &from, &snapshot)?;
    let mut coverage = coverage_from(&raw, &numstat, None);
    if coverage.files_reviewed.is_empty() && coverage.files_skipped.is_empty() {
        return Err(ErrorInfo::new(
            ErrorCode::NothingToReview,
            target.nothing_message(),
        ));
    }

    let diff_path = scratch.join("diff.patch");
    let diff_bytes = write_diff(&root, &from, &snapshot, &diff_path, false)?;
    let truncated = diff_bytes > max_diff_bytes;
    if truncated {
        use std::io::Read as _;

        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&diff_path)
            .map_err(|e| internal(format!("could not open the diff: {e}")))?;
        let mut cut = Vec::new();
        (&mut file)
            .take(max_diff_bytes)
            .read_to_end(&mut cut)
            .map_err(|e| internal(format!("could not read the diff: {e}")))?;
        if let Err(error) = std::str::from_utf8(&cut)
            && error.error_len().is_none()
        {
            // The byte limit can land inside a UTF-8 character.
            cut.truncate(error.valid_up_to());
        }
        file.set_len(cut.len() as u64)
            .map_err(|e| internal(format!("could not cut the diff: {e}")))?;
        // The diff lists files in the same order as `--raw`, so the files
        // whose header survived the cut are the first ones.
        coverage = coverage_from(&raw, &numstat, Some(diff_headers(&cut)));
    }

    add_worktree(&root, worktree, &snapshot)?;

    Ok(Prepared {
        repo_root: root,
        base: from,
        snapshot,
        worktree: worktree.to_path_buf(),
        diff_path,
        coverage: Coverage {
            truncated,
            diff_bytes,
            ..coverage
        },
    })
}

/// Options shared by saved delegate patches and generated apply commands.
pub const PATCH_DIFF_ARGS: &[&str] = &[
    "--binary",
    "--no-relative",
    "--no-color",
    "--no-ext-diff",
    "--no-renames",
    "--no-textconv",
    "--src-prefix=a/",
    "--dst-prefix=b/",
    "--unified=3",
    "--submodule=short",
];

/// Stream the diff straight into a file, never through a pipe buffer.
/// `binary` adds `--binary`, so the diff applies with `git apply` when it
/// holds binary files; a diff a model reads leaves it out.
fn write_diff(
    root: &Path,
    from: &str,
    to: &str,
    path: &Path,
    binary: bool,
) -> Result<u64, ErrorInfo> {
    let file =
        File::create(path).map_err(|e| internal(format!("could not create the diff file: {e}")))?;
    let args = if binary {
        PATCH_DIFF_ARGS
    } else {
        &[
            "--no-color",
            "--no-ext-diff",
            "--no-renames",
            "--no-textconv",
            // One header per submodule, so the headers of a cut diff line
            // up with `--raw`.
            "--submodule=short",
        ]
    };
    let mut cmd = git_command(root);
    cmd.arg("diff")
        .args(args)
        .args([from, to])
        .stdout(Stdio::from(file))
        .stderr(Stdio::null());
    let status = run_git(cmd, GIT_TIMEOUT)
        .map_err(|e| internal(format!("git diff: {e}")))?
        .status;
    if !status.success() {
        return Err(internal("git diff failed".to_string()));
    }
    std::fs::metadata(path)
        .map(|m| m.len())
        .map_err(|e| internal(format!("could not read the diff file: {e}")))
}

/// How many file headers (`diff --git `) a diff holds.
fn diff_headers(diff: &[u8]) -> usize {
    let header = b"diff --git ";
    let at_start = usize::from(diff.starts_with(header));
    at_start
        + diff
            .windows(header.len() + 1)
            .filter(|w| w[0] == b'\n' && &w[1..] == header)
            .count()
}

/// `git diff --raw -z` and `--numstat -z` between two commits.
fn changed_files(root: &Path, from: &str, to: &str) -> Result<(String, String), ErrorInfo> {
    let raw = git(
        root,
        &["diff", "--raw", "-z", "--no-renames", from, to],
        &[],
    )
    .map_err(|e| internal(format!("git diff --raw failed: {e}")))?;
    let numstat = git(
        root,
        &["diff", "--numstat", "-z", "--no-renames", from, to],
        &[],
    )
    .map_err(|e| internal(format!("git diff --numstat failed: {e}")))?;
    Ok((raw, numstat))
}

/// Which changed files the diff covers, and which are skipped. `in_diff`,
/// for a cut diff, is how many files it still holds, in `raw` order; the
/// rest are skipped as `size_limit`.
pub(crate) fn coverage_from(raw: &str, numstat: &str, in_diff: Option<usize>) -> Coverage {
    let mut binary = std::collections::HashSet::new();
    for entry in numstat.split('\0').filter(|e| !e.is_empty()) {
        let mut parts = entry.splitn(3, '\t');
        let (added, deleted, path) = (parts.next(), parts.next(), parts.next());
        if added == Some("-")
            && deleted == Some("-")
            && let Some(path) = path
        {
            binary.insert(path.to_string());
        }
    }

    let mut coverage = Coverage::default();
    let mut fields = raw.split('\0');
    let mut index = 0;
    while let Some(meta) = fields.next() {
        if meta.is_empty() {
            continue;
        }
        let Some(path) = fields.next() else { break };
        let cut_off = in_diff.is_some_and(|n| index >= n);
        // ":<old mode> <new mode> <old sha> <new sha> <status>"
        let mut parts = meta.trim_start_matches(':').split(' ');
        let old_mode = parts.next().unwrap_or_default();
        let new_mode = parts.next().unwrap_or_default();
        // A change of type (file, symlink, submodule) is written as a
        // deletion and a creation, with a header each.
        let kind = |mode: &str| u32::from_str_radix(mode, 8).unwrap_or(0) & 0o170_000;
        let type_change =
            kind(old_mode) != 0 && kind(new_mode) != 0 && kind(old_mode) != kind(new_mode);
        index += if type_change { 2 } else { 1 };
        let is = |mode: &str| new_mode == mode || (new_mode == "000000" && old_mode == mode);
        let reason = if is("160000") {
            Some("submodule")
        } else if is("120000") {
            Some("symlink")
        } else if binary.contains(path) {
            Some("binary")
        } else if cut_off {
            Some("size_limit")
        } else {
            None
        };
        match reason {
            Some(reason) => coverage.files_skipped.push(SkippedFile {
                path: path.to_string(),
                reason: reason.to_string(),
            }),
            None => coverage.files_reviewed.push(path.to_string()),
        }
    }
    coverage
}

fn add_worktree(root: &Path, worktree: &Path, commit: &str) -> Result<(), ErrorInfo> {
    if let Some(parent) = worktree.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| internal(format!("could not create {}: {e}", parent.display())))?;
    }
    let path = worktree.display().to_string();
    let existed = worktree.symlink_metadata().is_ok();
    git(
        root,
        &["worktree", "add", "--detach", "--quiet", &path, commit],
        &[],
    )
    .map(|_| ())
    .map_err(|e| {
        // git may have made and registered it before failing (a timeout
        // on its output, #350): undo that, never what was there before.
        if !existed {
            remove_worktree(root, worktree);
        }
        ErrorInfo::new(
            ErrorCode::WorktreeFailed,
            format!("git worktree add failed: {e}"),
        )
    })
}

/// Where a delegate job starts: a detached worktree at `base`, or at a
/// snapshot of the caller's uncommitted work on top of `HEAD`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DelegateStart {
    /// The repository root.
    pub repo_root: PathBuf,
    /// The commit the worktree starts from; the result is the diff from it.
    pub base: String,
    /// The worktree.
    pub worktree: PathBuf,
    /// The worktree's git directory (`<common>/worktrees/<id>`), read when
    /// the worktree was made. Collecting uses it instead of the worktree's
    /// `.git` file, which the backend can rewrite.
    pub git_dir: PathBuf,
    /// Whether `base` holds the caller's uncommitted changes.
    pub includes_uncommitted: bool,
    /// Paths copied in by [`copy_ignored`], relative to the repository
    /// root; collecting never stages anything under them.
    pub copied: Vec<PathBuf>,
    /// git's blob ids, unfiltered, of the copied files as they were copied
    /// ([`copy_fingerprints`]): collecting leaves out a staged file with
    /// one of them even if the caller changed the original meanwhile.
    #[serde(default)]
    pub copied_blobs: Vec<String>,
    /// The symlinks among the copies ([`copy_fingerprints`]): a staged
    /// symlink with one's target is left out once that copy is gone from
    /// its own path.
    #[serde(default)]
    pub copied_links: Vec<CopiedLink>,
    /// sha256 digests of the LF form of copied files with CRLF line
    /// endings ([`copy_fingerprints`]): a staged file whose bytes on disk
    /// have the same LF form is that copy, converted.
    #[serde(default)]
    pub copied_lf_digests: Vec<String>,
}

/// Prepare a delegate worktree. With no `base` the worktree starts at
/// `HEAD`, plus the caller's uncommitted changes and untracked files when
/// `include_uncommitted` is set. Nothing in the caller's tree, index or refs
/// changes.
pub fn prepare_delegate(
    workspace: &Path,
    base: Option<&str>,
    include_uncommitted: bool,
    scratch: &Path,
    worktree: &Path,
) -> Result<DelegateStart, ErrorInfo> {
    let root = repo_root(workspace)?;
    let head = resolve_commit(&root, "HEAD");
    let (commit, includes_uncommitted) = match base {
        Some(rev) => (
            resolve_commit(&root, rev).ok_or_else(|| {
                ErrorInfo::new(
                    ErrorCode::InvalidArgument,
                    format!("base `{rev}` does not name a commit in {}", root.display()),
                )
            })?,
            false,
        ),
        None if include_uncommitted => {
            let snapshot = snapshot_commit(&root, head.as_deref(), scratch, true)
                .map_err(|e| internal(format!("could not snapshot the changes: {e}")))?;
            let changed = head.as_deref() != Some(snapshot.as_str())
                && match &head {
                    Some(h) => {
                        git_line(&root, &["rev-parse", &format!("{h}^{{tree}}")], &[]).ok()
                            != git_line(&root, &["rev-parse", &format!("{snapshot}^{{tree}}")], &[])
                                .ok()
                    }
                    None => true,
                };
            if changed {
                (snapshot, true)
            } else {
                (head.clone().unwrap_or(snapshot), false)
            }
        }
        None => (
            head.clone().ok_or_else(|| {
                ErrorInfo::new(
                    ErrorCode::InvalidArgument,
                    format!("{} has no commits yet", root.display()),
                )
            })?,
            false,
        ),
    };
    add_worktree(&root, worktree, &commit)?;
    let git_dir = git_path(
        worktree,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    )
    .map_err(|e| {
        remove_worktree(&root, worktree);
        internal(format!("could not read the worktree's git directory: {e}"))
    })?;
    Ok(DelegateStart {
        repo_root: root,
        base: commit,
        worktree: worktree.to_path_buf(),
        git_dir,
        includes_uncommitted,
        copied: Vec::new(),
        copied_blobs: Vec::new(),
        copied_links: Vec::new(),
        copied_lf_digests: Vec::new(),
    })
}

/// What a delegate run changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DelegateChanges {
    /// The branch holding the result, `None` when nothing changed.
    pub branch: Option<String>,
    /// The last commit on it.
    pub head: Option<String>,
    /// Changed paths, relative to the repository root.
    pub changed_files: Vec<String>,
    /// `git diff --shortstat`.
    pub stat: String,
    /// Size of the diff file.
    pub diff_bytes: u64,
    /// `.git` entries the run left below the worktree root, removed before
    /// collecting, relative to the worktree.
    pub removed_git_entries: Vec<String>,
    /// Symlink changes left out before collecting, relative to the
    /// worktree: links that point outside it or could redirect an existing
    /// link, and base links the run turned into directories.
    pub removed_symlinks: Vec<String>,
    /// Base links whose resolution could not be followed to the end (too
    /// many links or steps, or an outside link that cannot be read or
    /// depends on the process following it), so every new link was left out.
    pub unresolved_links: Vec<String>,
    /// The run's own commits touched symlinks, or the job copied
    /// `worktree_copy` paths and the run made commits of its own or left a
    /// merge pending, so the result was made one commit on the base.
    pub squashed: bool,
    /// Files under a `worktree_copy` path that the run created or changed
    /// and that would otherwise have been committed, left out because
    /// copies never go in the commit. Relative to the repository root.
    pub left_out_under_copies: Vec<String>,
    /// Staged files outside the `worktree_copy` paths that held a copied
    /// file's content, or that a case-insensitive volume names like a copy,
    /// put back to the base. Relative to the repository root.
    pub left_out_copies_elsewhere: Vec<String>,
}

/// Remove every `.git` file or directory below `wt` except its own. A run
/// cannot make a real submodule (the common git directory is denied to
/// it), and git started by secondo outside the sandbox would read a
/// planted one's config, which can run commands (filters). Symlinks are not
/// followed.
fn nested_git(wt: &Path, remove: bool) -> Vec<String> {
    fn walk(dir: &Path, wt: &Path, remove: bool, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if entry.file_name() == ".git" && dir != wt {
                let removed = if !remove {
                    Ok(())
                } else if meta.is_dir() {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                if removed.is_ok() {
                    let rel = path.strip_prefix(wt).unwrap_or(&path);
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            } else if meta.is_dir() && !(dir == wt && entry.file_name() == ".git") {
                walk(&path, wt, remove, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(wt, wt, remove, &mut out);
    out.sort();
    out
}

/// The repository paths a symlink at `link` with text `target` passes
/// through, its destination last, or `None` when the link is refused. The
/// rule is strict rather than clever, so no spelling of a path can slip by:
/// refused are absolute targets, anything but printable ASCII (a NUL cuts
/// the target short at checkout), backslashes, `:` (drive letters and NTFS
/// streams such as `.git::$INDEX_ALLOCATION`), any
/// `.git` component (also `.GIT`, `.git.` and `git~1`), `..` after a named
/// component (the OS resolves a link before the `..` that follows it), and
/// `..` above the repository root.
fn link_path(link: &str, target: &str) -> Option<Vec<String>> {
    if !target.bytes().all(|b| (b' '..=b'~').contains(&b))
        || target.starts_with('/')
        || target.contains(['\\', ':'])
    {
        return None;
    }
    let mut parts: Vec<String> = link.split('/').map(str::to_string).collect();
    parts.pop();
    let mut visited = Vec::new();
    let mut named = false;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if named {
                    return None;
                }
                parts.pop()?;
            }
            name => {
                let trimmed = name.trim_end_matches(['.', ' ']);
                if trimmed.eq_ignore_ascii_case(".git") || trimmed.eq_ignore_ascii_case("git~1") {
                    return None;
                }
                named = true;
                parts.push(name.to_string());
                visited.push(parts.join("/"));
            }
        }
    }
    Some(visited)
}

/// The paths, lowercased, that resolving the link at `link` with `target`
/// visits, following `links` (lowercased path to the targets of the base
/// links with that name) through chains. A new link at any of them would
/// change where this link resolves: `d -> a/b/../..` points above the root
/// once `a/b -> .` exists, and `docs -> X/kept/bin` reaches `kept -> /usr`
/// once `X -> .` exists. A walk that leaves the repository, through an
/// absolute target or `..` at its top, follows the filesystem outside it
/// (see [`walk_outside`]), and goes on inside if it comes back to `root`
/// under any spelling. `None` when the walk is too long to finish or cannot
/// be followed, which the caller treats as unsafe.
fn redirectable(
    link: &str,
    target: &str,
    links: &std::collections::HashMap<String, Vec<String>>,
    root: &Path,
) -> Option<Vec<String>> {
    type Queue = std::collections::VecDeque<String>;
    type State = (Vec<String>, Queue, usize);
    let split = |t: &str| -> Queue { t.split('/').map(str::to_string).collect() };
    let mut out = Vec::new();
    let mut stack: Vec<State> = Vec::new();
    // A state seen before leads nowhere new: a looping link, such as
    // `loop -> loop`, ends its own branch of the walk rather than all of it.
    let mut seen: std::collections::HashSet<(Vec<String>, Vec<String>)> =
        std::collections::HashSet::new();
    let mut parts: Vec<String> = link.split('/').map(str::to_string).collect();
    parts.pop();
    let mut steps = 0;
    if target.starts_with('/') {
        match walk_outside(Path::new("/"), split(target), root, &mut steps)? {
            Some(rest) => {
                seen.insert((Vec::new(), rest.iter().cloned().collect()));
                stack.push((Vec::new(), rest, 0));
            }
            None => return Some(out),
        }
    } else {
        seen.insert((parts.clone(), split(target).into_iter().collect()));
        stack.push((parts, split(target), 0));
    }
    while let Some((mut parts, mut queue, hops)) = stack.pop() {
        while let Some(part) = queue.pop_front() {
            steps += 1;
            if steps > 4096 {
                return None;
            }
            match part.as_str() {
                "" | "." => {}
                ".." => {
                    if parts.pop().is_none() {
                        // Above the root: on outside, and back in if the
                        // rest of the path returns.
                        let parent = root.parent().unwrap_or(root);
                        match walk_outside(parent, std::mem::take(&mut queue), root, &mut steps)? {
                            Some(rest) => queue = rest,
                            None => break,
                        }
                    }
                }
                _ => {
                    parts.push(part);
                    let path = parts.join("/").to_lowercase();
                    out.push(path.clone());
                    if let Some(next) = links.get(&path) {
                        // Follow every base link with this name; a name that
                        // differs only in case may resolve to either.
                        parts.pop();
                        if hops >= 64 {
                            return None;
                        }
                        for t in next {
                            let mut q = split(t);
                            q.extend(queue.iter().cloned());
                            if t.starts_with('/') {
                                if let Some(rest) =
                                    walk_outside(Path::new("/"), q, root, &mut steps)?
                                    && seen.insert((Vec::new(), rest.iter().cloned().collect()))
                                {
                                    stack.push((Vec::new(), rest, hops + 1));
                                }
                            } else if seen.insert((parts.clone(), q.iter().cloned().collect())) {
                                stack.push((parts.clone(), q, hops + 1));
                            }
                        }
                        break;
                    }
                }
            }
        }
    }
    Some(out)
}

/// Resolves `path` from the directory `from`, outside the repository, as
/// the filesystem would: symlinks are read and followed, `..` goes to the
/// real parent. Returns the components left when the walk reaches the
/// directory `root` (compared by identity, so `/tmp` for `/private/tmp`, a
/// symlinked parent, a case variant or a `..` detour all count), `Some(None)`
/// when it never does (a missing component ends it, as it would end the
/// lookup, and so does a loop of links), and `None` when it cannot be
/// followed: a link that is not UTF-8,
/// too many links or steps (`steps` is shared with the caller's walk), or a
/// link under `/proc` or `/dev`, whose target depends on the process that
/// follows it. Not seen: a directory of the repository reached without
/// passing through `root`, such as a bind mount of a subdirectory.
fn walk_outside(
    from: &Path,
    mut queue: std::collections::VecDeque<String>,
    root: &Path,
    steps: &mut usize,
) -> Option<Option<std::collections::VecDeque<String>>> {
    let root_id = dir_id(root)?;
    let is_root = |p: &Path| dir_id(p).is_some_and(|id| id == root_id);
    let mut cur = from.to_path_buf();
    let mut hops = 0;
    // `cur` never holds a link, so a state repeated after following one is
    // a loop, which the lookup ends with ELOOP: it never reaches the root.
    let mut seen: std::collections::HashSet<(PathBuf, Vec<String>)> =
        std::collections::HashSet::new();
    if is_root(&cur) {
        return Some(Some(queue));
    }
    while let Some(part) = queue.pop_front() {
        *steps += 1;
        if *steps > 4096 {
            return None;
        }
        match part.as_str() {
            "" | "." => continue,
            ".." => {
                cur.pop();
            }
            name => cur.push(name),
        }
        let Ok(meta) = std::fs::symlink_metadata(&cur) else {
            return Some(None);
        };
        if meta.is_symlink() {
            hops += 1;
            if hops > 64 || cur.starts_with("/proc") || cur.starts_with("/dev") {
                return None;
            }
            let target = std::fs::read_link(&cur).ok()?;
            let target = target.to_str()?.to_string();
            cur.pop();
            if target.starts_with('/') {
                cur = PathBuf::from("/");
            }
            for p in target.split('/').rev() {
                queue.push_front(p.to_string());
            }
            if !seen.insert((cur.clone(), queue.iter().cloned().collect())) {
                return Some(None);
            }
        } else if meta.is_dir() && is_root(&cur) {
            return Some(Some(queue));
        }
    }
    Some(None)
}

/// What identifies a directory: device and inode on Unix, the canonical
/// path elsewhere.
#[cfg(unix)]
fn dir_id(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn dir_id(p: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(p).ok()
}

/// A staged symlink [`collect_delegate`] leaves out of the result.
struct UnsafeLink {
    path: String,
    /// The base commit has an entry at `path`, restored instead of removed.
    in_base: bool,
}

/// Runs a git command in the job worktree and returns its stdout.
type RunRaw<'a> = &'a dyn Fn(&[&str], Option<&[u8]>) -> Result<Vec<u8>, String>;

/// Staged symlinks that are new or changed since `base` and are refused by
/// [`link_path`] or pass through another link: one in the index (compared
/// without case, as macOS and Windows resolve paths), or one in the
/// caller's tree at `caller`, which holds ignored links the run never saw.
/// A new link is also refused where it could redirect another link: where
/// the base or the caller's tree has any entry (the caller's ignored links
/// may pass through it), or at a path that resolving a base link visits,
/// following chains of base links, and the name must be ASCII. A base link
/// the run replaced with a directory is restored, with any path under it
/// that differs only in case. What remains open is a link in the caller's
/// tree that is not in the base (an ignored link, or a tracked one when the
/// job's base is older than HEAD or leaves out uncommitted work) passing
/// through a path that exists nowhere.
/// Read from the index, not the filesystem, so a link the run made hard to
/// delete, or a placeholder file standing in for a link where
/// `core.symlinks` is off, is judged as git will commit it. A path or
/// target that is not UTF-8 is an error: it cannot be checked or named.
fn unsafe_symlinks(run: RunRaw<'_>, base: &str, caller: &Path) -> Result<LinkCheck, String> {
    let utf8 = |b: &[u8]| {
        std::str::from_utf8(b)
            .map(str::to_string)
            .map_err(|_| "a staged symlink has a name or target that is not UTF-8".to_string())
    };
    let raw = run(
        &["diff", "--cached", "--raw", "-z", "--no-renames", base],
        None,
    )?;
    let mut fields = raw.split(|b| *b == 0);
    let mut candidates = Vec::new();
    let mut gone_links = Vec::new();
    while let Some(meta) = fields.next() {
        let Some(path) = fields.next() else { break };
        let meta = String::from_utf8_lossy(meta);
        let cols: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        if cols.len() < 5 {
            continue;
        }
        if cols[1] == "120000" && !cols[4].starts_with('D') {
            candidates.push((utf8(path)?, cols[3].to_string(), cols[0] != "000000"));
        } else if cols[0] == "120000" {
            gone_links.push(String::from_utf8_lossy(path).into_owned());
        }
    }
    let mut index_links = std::collections::HashSet::new();
    let mut index_paths = Vec::new();
    for entry in run(&["ls-files", "-s", "-z"], None)?.split(|b| *b == 0) {
        let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let path = String::from_utf8_lossy(&entry[tab + 1..]).into_owned();
        if entry.starts_with(b"120000 ") {
            index_links.insert(path.to_lowercase());
        }
        index_paths.push(path);
    }
    // A base link the run turned into a directory changes where every link
    // through it resolves (`d -> e/../..` with `e -> a/b`), so the whole
    // path goes back to its base version.
    // Paths under it that differ only in case are unstaged too, since a
    // case-insensitive checkout would make the same directory.
    let mut flagged = Vec::new();
    for gone in gone_links {
        let lower = gone.to_lowercase();
        let prefix = format!("{lower}/");
        let under: Vec<&String> = index_paths
            .iter()
            .filter(|p| p.to_lowercase().starts_with(&prefix))
            .collect();
        if under.is_empty() {
            continue;
        }
        for p in under {
            if !p.starts_with(&format!("{gone}/")) {
                flagged.push(UnsafeLink {
                    path: p.clone(),
                    in_base: false,
                });
            }
        }
        flagged.push(UnsafeLink {
            path: gone,
            in_base: true,
        });
    }
    if candidates.is_empty() {
        return Ok(LinkCheck {
            flagged,
            unresolved: Vec::new(),
        });
    }
    // The base tree's directories and links, with every link's target read
    // in one process. Names that are not UTF-8 are compared lossily.
    let mut occupied = std::collections::HashSet::new();
    let mut base_links = Vec::new();
    for entry in run(&["ls-tree", "-r", "-t", "-z", base], None)?.split(|b| *b == 0) {
        let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&entry[..tab]);
        let path = String::from_utf8_lossy(&entry[tab + 1..]).into_owned();
        let mut cols = meta.split(' ');
        let (mode, oid) = (cols.next().unwrap_or(""), cols.nth(1).unwrap_or(""));
        occupied.insert(path.to_lowercase());
        if mode == "120000" {
            base_links.push((path, oid.to_string()));
        }
    }
    let mut links: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut targets = Vec::new();
    if !base_links.is_empty() {
        let input: String = base_links
            .iter()
            .map(|(_, oid)| format!("{oid}\n"))
            .collect();
        let out = run(&["cat-file", "--batch"], Some(input.as_bytes()))?;
        let mut rest = &out[..];
        for (path, _) in &base_links {
            let nl = rest
                .iter()
                .position(|b| *b == b'\n')
                .ok_or("short cat-file output")?;
            let header = String::from_utf8_lossy(&rest[..nl]);
            let size: usize = header
                .rsplit(' ')
                .next()
                .and_then(|n| n.parse().ok())
                .ok_or("bad cat-file output")?;
            let body = rest
                .get(nl + 1..nl + 1 + size)
                .ok_or("short cat-file output")?;
            let target = String::from_utf8_lossy(body).into_owned();
            links
                .entry(path.to_lowercase())
                .or_default()
                .push(target.clone());
            targets.push((path.clone(), target));
            rest = rest.get(nl + 2 + size..).unwrap_or_default();
        }
    }
    let mut sensitive = std::collections::HashSet::new();
    let mut unresolved = Vec::new();
    let root = std::fs::canonicalize(caller).unwrap_or_else(|_| caller.to_path_buf());
    for (path, target) in &targets {
        match redirectable(path, target, &links, &root) {
            Some(paths) => sensitive.extend(paths),
            None => unresolved.push(path.clone()),
        }
    }
    let complete = unresolved.is_empty();
    let redirects = |p: &str| {
        let lower = p.to_lowercase();
        occupied.contains(&lower)
            || sensitive.contains(&lower)
            || std::fs::symlink_metadata(caller.join(p)).is_ok()
    };
    let through_link = |p: &str| {
        index_links.contains(&p.to_lowercase())
            || std::fs::symlink_metadata(caller.join(p)).is_ok_and(|m| m.file_type().is_symlink())
    };
    for (path, blob, in_base) in candidates {
        let target = utf8(&run(&["cat-file", "blob", &blob], None)?)?;
        // Names are compared lowercased, which matches the filesystem's
        // folding only for ASCII, so a new link needs an ASCII name.
        let safe = complete
            && path.is_ascii()
            && !redirects(&path)
            && link_path(&path, &target)
                .is_some_and(|visited| visited.iter().all(|p| !through_link(p)));
        if !safe {
            flagged.push(UnsafeLink { path, in_base });
        }
    }
    flagged.sort_by(|a, b| a.path.cmp(&b.path));
    unresolved.sort();
    Ok(LinkCheck {
        flagged,
        unresolved,
    })
}

/// What [`unsafe_symlinks`] found.
struct LinkCheck {
    flagged: Vec<UnsafeLink>,
    /// Base links whose resolution could not be followed to the end, which
    /// leaves every new link out.
    unresolved: Vec<String>,
}

/// Keep exact names for the common case. Build the folded lookup only if
/// an indexed spelling resolves on disk and is absent from the listing.
#[derive(Default)]
struct DirectoryNames {
    exact: HashSet<OsString>,
    folded: Option<HashMap<Vec<u8>, Vec<OsString>>>,
}

fn folded_name(name: &OsStr, precompose: bool) -> Vec<u8> {
    match name.to_str() {
        Some(name) if precompose => name.to_lowercase().nfc().collect::<String>().into_bytes(),
        Some(name) => name.to_lowercase().into_bytes(),
        None => name.as_encoded_bytes().to_ascii_lowercase(),
    }
}

/// Find the worktree spelling of an indexed path. Only use a different
/// name when the indexed spelling is absent from the directory listing
/// but still resolves on disk. Do not walk through links.
fn worktree_spelling(
    worktree: &Path,
    path: &Path,
    precompose: bool,
    directories: &mut HashMap<PathBuf, DirectoryNames>,
) -> Option<PathBuf> {
    let mut actual = PathBuf::new();
    for component in path.components() {
        let name = component.as_os_str();
        let names = directories.entry(actual.clone()).or_insert_with(|| {
            let directory = worktree.join(&actual);
            let mut names = DirectoryNames::default();
            if std::fs::symlink_metadata(&directory).is_ok_and(|meta| meta.is_dir())
                && let Ok(entries) = std::fs::read_dir(&directory)
            {
                names
                    .exact
                    .extend(entries.flatten().map(|entry| entry.file_name()));
            }
            names
        });
        if names.exact.contains(name) {
            actual.push(name);
            continue;
        }
        let folded = names.folded.get_or_insert_with(|| {
            let mut folded = HashMap::<_, Vec<_>>::new();
            for entry in &names.exact {
                folded
                    .entry(folded_name(entry, precompose))
                    .or_default()
                    .push(entry.clone());
            }
            folded
        });
        let [candidate] = folded.get(&folded_name(name, precompose))?.as_slice() else {
            return None;
        };
        if std::fs::symlink_metadata(worktree.join(&actual).join(name)).is_err() {
            return None;
        }
        actual.push(candidate);
    }
    Some(actual)
}

type IndexEntries<'a> = HashMap<&'a [u8], &'a [u8]>;

fn index_entries(index: &[u8]) -> IndexEntries<'_> {
    index
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let tab = entry.iter().position(|byte| *byte == b'\t')?;
            Some((&entry[tab + 1..], &entry[..tab]))
        })
        .collect()
}

struct IndexCaseRename<'a> {
    old: &'a [u8],
    metadata: &'a [u8],
    oid_len: usize,
}

fn indexed_case_renames<'a>(
    worktree: &Path,
    precompose: bool,
    indexed: &IndexEntries<'a>,
) -> HashMap<Vec<u8>, Option<IndexCaseRename<'a>>> {
    let mut directories = HashMap::new();
    let mut renames = HashMap::new();
    for (&old, &metadata) in indexed {
        let mut fields = metadata.split(|byte| *byte == b' ');
        let (Some(mode), Some(oid), Some(b"0")) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if mode == b"160000" {
            continue;
        }
        let old_path = path_from_bytes(old);
        let Some(actual) = worktree_spelling(worktree, &old_path, precompose, &mut directories)
        else {
            continue;
        };
        if actual == old_path {
            continue;
        }
        let new = if precompose && let Some(name) = actual.to_str() {
            name.nfc().collect::<String>().into_bytes()
        } else if cfg!(windows) {
            git_spelling(&actual).into_bytes()
        } else {
            path_bytes(&actual)
        };
        if new != old {
            // More than one indexed spelling can alias the same name.
            // Collect no rename when there is no unique old entry.
            renames
                .entry(new)
                .and_modify(|rename| *rename = None)
                .or_insert(Some(IndexCaseRename {
                    old,
                    metadata,
                    oid_len: oid.len(),
                }));
        }
    }
    renames
}

/// Unstaged spelling changes on a case-insensitive checkout, using raw
/// `git ls-files --stage -z` output. The pairs are sorted by indexed path.
pub fn unstaged_case_renames(
    worktree: &Path,
    precompose: bool,
    index: &[u8],
) -> Vec<(Vec<u8>, Vec<u8>)> {
    let indexed = index_entries(index);
    let mut renames: Vec<_> = indexed_case_renames(worktree, precompose, &indexed)
        .into_iter()
        .filter_map(|(new, rename)| {
            let rename = rename?;
            (!indexed.contains_key(new.as_slice())).then(|| (rename.old.to_vec(), new))
        })
        .collect();
    renames.sort_unstable();
    renames
}

/// On a case-insensitive checkout, git add can keep the old spelling even
/// though it stages the contents from the new one. Move that index entry to
/// the spelling on disk, keeping Git's staged mode and object ID.
fn stage_case_renames(worktree: &Path, precompose: bool, run: &RawGit<'_>) -> Result<(), String> {
    let index = run(&["ls-files", "--stage", "-z"], None)?;
    let indexed = index_entries(&index);
    let renames = indexed_case_renames(worktree, precompose, &indexed);

    // Git can stage both spellings, for example when non-ASCII letters
    // change case. Keep the new index entry and remove its stale alias
    // unless both names were already tracked in HEAD.
    let additions = if renames
        .keys()
        .any(|new| indexed.contains_key(new.as_slice()))
    {
        run(
            &[
                "diff",
                "--cached",
                "--name-only",
                "--no-renames",
                "--diff-filter=A",
                "-z",
            ],
            None,
        )?
    } else {
        Vec::new()
    };
    let added: HashSet<_> = additions.split(|byte| *byte == 0).collect();
    let mut update = Vec::new();
    for (new, rename) in renames {
        let Some(IndexCaseRename {
            old,
            metadata,
            oid_len,
        }) = rename
        else {
            continue;
        };
        let target_exists = indexed.contains_key(new.as_slice());
        if target_exists && !(added.contains(old) || added.contains(new.as_slice())) {
            continue;
        }
        update.extend_from_slice(b"0 ");
        update.resize(update.len() + oid_len, b'0');
        update.push(b'\t');
        update.extend_from_slice(old);
        update.push(0);
        if !target_exists {
            update.extend_from_slice(metadata);
            update.push(b'\t');
            update.extend_from_slice(&new);
            update.push(0);
        }
    }
    if !update.is_empty() {
        run(&["update-index", "-z", "--index-info"], Some(&update))?;
    }
    Ok(())
}

/// Stage the working tree into the index selected by `env`. Return whether
/// Git ignores case, which delegate collection also uses to exclude copies.
fn stage_working_tree(worktree: &Path, env: &[(&str, &str)]) -> Result<bool, String> {
    git(worktree, &["add", "-A"], env).map_err(|e| format!("git add failed: {e}"))?;
    let enabled = |key| {
        git_line(worktree, &["config", "--bool", key], env).is_ok_and(|value| value == "true")
    };
    let ignore_case = enabled("core.ignoreCase");
    if ignore_case {
        let precompose = cfg!(target_os = "macos") && enabled("core.precomposeUnicode");
        let run = |args: &[&str], input: Option<&[u8]>| git_raw(worktree, args, env, input);
        stage_case_renames(worktree, precompose, &run)
            .map_err(|e| format!("could not stage case-only renames: {e}"))?;
    }
    Ok(ignore_case)
}

/// What a delegate worktree held at one moment: its `HEAD`, its index and
/// its files. Two captures are of the same state only when all three are
/// equal; the tree a result is made from can be equal for different
/// states, since it leaves things out.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DelegateSnapshot {
    /// The commit `HEAD` names.
    pub head: String,
    /// A digest of every entry of the index.
    pub index: String,
    /// The tree of the files as `git add -A` stages them.
    pub files: String,
}

/// A delegate worktree captured as commits, with nothing written to its
/// `HEAD`, its index or any ref.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DelegateCapture {
    /// What the worktree held.
    pub snapshot: DelegateSnapshot,
    /// The result commit, `None` when nothing changed from the base.
    pub commit: Option<String>,
    /// A commit that holds what the result does not: the files as they
    /// were before anything was left out, content staged and then changed
    /// again, and the run's own commits when the result is one commit.
    /// `None` when the result holds everything.
    pub source: Option<String>,
    /// `HEAD` was not at or after the base, so the result is one commit on
    /// the base and `HEAD` is kept in `source`.
    pub off_base: bool,
    /// What changed, with no branch.
    pub changes: DelegateChanges,
}

/// The files, relative to `scratch`, that hold the copies of the index.
const INDEX_REAL: &str = "index.real";
const INDEX_WORK: &str = "index.work";
const INDEX_STAGED: &str = "index.staged";

/// The environment for git in a delegate worktree: the git directory
/// recorded at the start (the backend could rewrite the worktree's `.git`
/// file to point at a repository whose config runs commands), and a
/// private index, so the worktree's own index is only ever read.
fn worktree_env(start: &DelegateStart, index: &Path) -> Vec<(&'static str, String)> {
    vec![
        ("GIT_DIR", start.git_dir.to_string_lossy().into_owned()),
        (
            "GIT_WORK_TREE",
            start.worktree.to_string_lossy().into_owned(),
        ),
        ("GIT_INDEX_FILE", index.to_string_lossy().into_owned()),
    ]
}

/// A captured worktree before anything is left out.
struct CapturedState {
    snapshot: DelegateSnapshot,
    ignore_case: bool,
    removed_git_entries: Vec<String>,
}

/// Read the worktree's `HEAD`, copy its index, and stage its files into
/// a second copy. With `sanitize`, nested `.git` entries are removed
/// first, as collection always has; without it, one that is there is a
/// change since the capture.
fn capture_state(
    start: &DelegateStart,
    scratch: &Path,
    sanitize: bool,
) -> Result<CapturedState, ErrorInfo> {
    let wt = &start.worktree;
    if !wt.is_dir() || std::fs::symlink_metadata(wt).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(internal(format!(
            "{} is not a worktree directory",
            wt.display()
        )));
    }
    // A git process writing the index now would be copied half done.
    if start.git_dir.join("index.lock").exists() {
        return Err(internal(
            "the worktree's index is locked: a git process may be writing it".to_string(),
        ));
    }
    let removed_git_entries = if sanitize {
        nested_git(wt, true)
    } else {
        let found = nested_git(wt, false);
        if !found.is_empty() {
            return Err(internal(format!(
                "the worktree holds .git entries: {}",
                found.join(", ")
            )));
        }
        Vec::new()
    };
    std::fs::create_dir_all(scratch)
        .map_err(|e| internal(format!("could not create {}: {e}", scratch.display())))?;
    let real = scratch.join(INDEX_REAL);
    let work = scratch.join(INDEX_WORK);
    let env_of = |index: &Path| worktree_env(start, index);
    let run = |index: &Path, args: &[&str]| {
        let envs = env_of(index);
        let envs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        git(wt, args, &envs)
    };
    let head = run(
        &real,
        &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
    )
    .map(|head| head.trim().to_string())
    .map_err(|e| internal(format!("the worktree's HEAD names no commit: {e}")))?;
    let _ = std::fs::remove_file(&real);
    let own = start.git_dir.join("index");
    if own.exists() {
        copy_index(&own, &real)
            .map_err(|e| internal(format!("could not copy the worktree's index: {e}")))?;
    } else {
        // No index: git reads that as an empty one, where every file of
        // `HEAD` is staged as deleted. Nothing staged is lost by it.
        run(&real, &["read-tree", "--empty"])
            .map_err(|e| internal(format!("git read-tree failed: {e}")))?;
    }
    let entries = {
        let envs = env_of(&real);
        let envs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        git_raw(wt, &["ls-files", "--stage", "-z"], &envs, None)
            .map_err(|e| internal(format!("could not read the worktree's index: {e}")))?
    };
    let index = sha256_hex(&entries);
    copy_index(&real, &work).map_err(|e| internal(format!("could not copy the index: {e}")))?;
    let envs = env_of(&work);
    let envs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let ignore_case = stage_working_tree(wt, &envs).map_err(internal)?;
    let files = run(&work, &["write-tree"])
        .map(|tree| tree.trim().to_string())
        .map_err(|e| internal(format!("git write-tree failed: {e}")))?;
    Ok(CapturedState {
        snapshot: DelegateSnapshot { head, index, files },
        ignore_case,
        removed_git_entries,
    })
}

impl DelegateSnapshot {
    /// A snapshot from its recorded parts.
    pub fn new(head: String, index: String, files: String) -> Self {
        Self { head, index, files }
    }
}

/// Whether git can read a repository at `dir` now.
pub fn is_repository(dir: &Path) -> bool {
    dir.is_dir() && git(dir, &["rev-parse", "--git-dir"], &[]).is_ok()
}

/// What a delegate worktree holds now, for comparing with an earlier
/// capture. Reads only: the worktree's `HEAD` and index are not written,
/// and no file in it is changed. `scratch` is a directory of the caller's
/// for the private copies of the index.
pub fn delegate_snapshot(
    start: &DelegateStart,
    scratch: &Path,
) -> Result<DelegateSnapshot, ErrorInfo> {
    capture_state(start, scratch, false).map(|state| state.snapshot)
}

/// The commits named by the files git leaves in a git directory while an
/// operation is pending (`MERGE_HEAD` and the like), that still resolve.
fn pending_heads(start: &DelegateStart, names: &[&str]) -> Vec<String> {
    let mut heads = Vec::new();
    for name in names {
        let Ok(text) = std::fs::read_to_string(start.git_dir.join(name)) else {
            continue;
        };
        for line in text.lines() {
            let id = line.split_whitespace().next().unwrap_or_default();
            if let Some(commit) = resolve_commit(&start.repo_root, id).filter(|_| !id.is_empty())
                && !heads.contains(&commit)
            {
                heads.push(commit);
            }
        }
    }
    heads
}

/// Capture what a delegate run left in its worktree as commits in the
/// repository, without writing the worktree's `HEAD`, its index, or any
/// ref. The result commit is made as collection always made it: the files
/// as `git add -A` stages them, less copied inputs and unsafe links, on
/// top of the worktree's `HEAD`, or as one commit on the base where the
/// run's own commits cannot be kept. What that leaves out is kept in
/// `source`.
///
/// `scratch` is a directory of the caller's for the private index.
pub fn capture_delegate(
    start: &DelegateStart,
    message: &str,
    scratch: &Path,
) -> Result<DelegateCapture, ErrorInfo> {
    let wt = &start.worktree;
    let state = capture_state(start, scratch, true)?;
    let CapturedState {
        snapshot,
        ignore_case,
        removed_git_entries,
    } = state;
    let work = scratch.join(INDEX_WORK);
    let in_wt = |extra: &[(&'static str, &str)]| -> Vec<(&'static str, String)> {
        let mut envs = worktree_env(start, &work);
        envs.extend(extra.iter().map(|(k, v)| (*k, v.to_string())));
        envs
    };
    let run_wt = |args: &[&str], extra: &[(&'static str, &str)]| {
        let envs = in_wt(extra);
        let envs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        git(wt, args, &envs)
    };
    let root = &start.repo_root;
    let fail = |what: &str, e: String| internal(format!("{what}: {e}"));
    let head = snapshot.head.clone();
    // `HEAD` is the run's only while it is at or after the base. One moved
    // elsewhere (a branch checked out in the worktree, say) is not a
    // history to build on: the result is one commit on the base, and that
    // `HEAD` is kept in the source.
    let on_base = run_wt(&["merge-base", "--is-ancestor", &start.base, &head], &[]).is_ok();
    // Commits the backend made itself are kept, unless one of them touches
    // a symlink: only the final tree is checked, so such a result becomes
    // one commit on the base and no unchecked link is left in its history.
    let own_commits_touch_links = on_base
        && run_wt(
            &[
                "log",
                "--raw",
                "-z",
                "--no-renames",
                "--format=",
                &format!("{}..{head}", start.base),
            ],
            &[],
        )
        .map_err(|e| fail("git log failed", e))?
        .contains("120000");
    // Nor is a copied path (an `.env`, say) left in their history: the
    // final tree drops copies, but a commit that added one would still
    // carry it into the result. Matching paths through history misses
    // merges, renames and case variants, so with copies the result is
    // always rebuilt as one commit on the base, which also drops the second
    // parent of a merge the run left pending.
    let merge_heads = pending_heads(start, &["MERGE_HEAD"]);
    let copies = !start.copied.is_empty();
    let own_history = copies
        && (head != start.base
            || !merge_heads.is_empty()
            || start.git_dir.join("MERGE_HEAD").exists());
    let squash = own_commits_touch_links || copies || !on_base;
    let envs = in_wt(&[]);
    let envs: Vec<_> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let run_raw = |args: &[&str], input: Option<&[u8]>| git_raw(wt, args, &envs, input);
    // Copies from worktree_copy never go in the commit, even if the run
    // changed .gitignore. Nothing under them was tracked at the base.
    let mut left_out_under_copies = Vec::new();
    let mut left_out_copies_elsewhere = Vec::new();
    if !start.copied.is_empty() {
        // Copied names are paths, not patterns: `cache[1].dat` must not
        // match a `cache1.dat` the run made. They go in batches, so a long
        // list stays under Windows' command-line limit; as arguments, git
        // applies its own filename normalization to them.
        let literal = [("GIT_LITERAL_PATHSPECS", "1")];
        let paths: Vec<String> = start.copied.iter().map(|p| git_spelling(p)).collect();
        let mut batches: Vec<&[String]> = Vec::new();
        let (mut start_at, mut len) = (0, 0);
        for (i, p) in paths.iter().enumerate() {
            if i > start_at && len + p.len() + 3 > COPIED_PATH_BYTES_PER_CALL {
                batches.push(&paths[start_at..i]);
                (start_at, len) = (i, 0);
            }
            len += p.len() + 3;
        }
        if start_at < paths.len() {
            batches.push(&paths[start_at..]);
        }
        for batch in batches {
            // What the run made there: staged files that are not a plain
            // copy of the workspace's file.
            // Against the base, where nothing under them was tracked, so
            // files the run committed itself count too.
            let mut args = vec!["diff", "--cached", "--name-only", "-z", &start.base, "--"];
            args.extend(batch.iter().map(String::as_str));
            let staged =
                run_wt(&args, &literal).map_err(|e| fail("git diff --cached failed", e))?;
            left_out_under_copies.extend(
                staged
                    .split('\0')
                    .filter(|n| !n.is_empty())
                    .filter(|n| !same_entry(&wt.join(n), &root.join(n)))
                    .map(str::to_string),
            );
            let mut args = vec!["rm", "-r", "-q", "--cached", "--ignore-unmatch", "--"];
            args.extend(batch.iter().map(String::as_str));
            run_wt(&args, &literal).map_err(|e| fail("git rm --cached failed", e))?;
        }
        // A copy can also reach the tree under another name: moved by the
        // run, or spelled in another case on a volume that ignores case.
        // Staged files whose bytes in the worktree equal a copied file's,
        // or named like a copy but for case where git ignores it, go back
        // to their exact base entries (or out of the index).
        let raw = |args: &[&str], input: Option<&[u8]>| {
            let envs = in_wt(&literal);
            let envs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
            git_raw(wt, args, &envs, input)
        };
        let lower: Vec<String> = paths.iter().map(|p| p.to_lowercase()).collect();
        // The filesystem can fold names, perhaps also Unicode forms that
        // lowercasing cannot compare (a decomposed `café` staged as
        // `CAFÉ`), whatever git's setting says: the copies as the
        // filesystem finds them now, by identity.
        let copy_ids: std::collections::HashSet<(u64, u64)> = paths
            .iter()
            .filter_map(|p| entry_id(wt, Path::new(p)))
            .collect();
        let staged = raw(
            &[
                "diff",
                "--cached",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "--diff-filter=d",
                "-z",
                &start.base,
            ],
            None,
        )
        .map_err(|e| fail("git diff --cached failed", e))?;
        let copies = CopiedFiles::scan(root, wt, &start.copied);
        // Each entry is `:<old mode> <new mode> <old id> <new id> <status>`
        // then the path; the old mode and id are the base entry to restore.
        let mut entries = Vec::new();
        let mut fields = staged.split(|&b| b == 0);
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            let meta = String::from_utf8_lossy(meta);
            let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            if let [old_mode, new_mode, old_id, new_id, ..] = parts.as_slice() {
                entries.push((
                    path,
                    old_mode.to_string(),
                    old_id.to_string(),
                    new_id.to_string(),
                    *new_mode == "120000",
                ));
            }
        }
        // Staging can change bytes (line endings), so the staged blob is
        // checked against the copies' blobs too.
        let copied_blobs = copies.blob_ids(entries.iter().map(|e| e.3.as_str()), &raw);
        // Targets of copied symlinks no longer at their own path as they
        // were copied (same target, reached through real directories): a
        // staged symlink with one is that copy moved.
        let moved_links: std::collections::HashSet<&str> = start
            .copied_links
            .iter()
            .filter(|l| {
                link_target_at(wt, &path_from_bytes(&l.path)).map(|t| sha256_hex(&t))
                    != Some(l.target_digest.clone())
            })
            .map(|l| l.target_digest.as_str())
            .collect();
        // Fingerprints taken when copying, sorted for search: they match the
        // staged blob, or the file's own bytes where staging changed them.
        let mut fingerprints = start.copied_blobs.clone();
        fingerprints.sort();
        let fingerprinted = |id: &str| {
            fingerprints
                .binary_search_by(|f| f.as_str().cmp(id))
                .is_ok()
        };
        let mut lf_digests = start.copied_lf_digests.clone();
        lf_digests.sort();
        let mut unfiltered: Vec<(usize, PathBuf)> = Vec::new();
        let mut by_digest: Vec<usize> = Vec::new();
        let mut taken = vec![false; entries.len()];
        let mut moved: Vec<(&[u8], String)> = Vec::new();
        for (i, (path, old_mode, old_id, new_id, link)) in entries.iter().enumerate() {
            let path: &[u8] = path;
            let shown = String::from_utf8_lossy(path);
            let by_case = (ignore_case && {
                let p = shown.to_lowercase();
                lower.iter().any(|c| {
                    p == *c
                        || p.strip_prefix(c.as_str())
                            .is_some_and(|r| r.starts_with('/'))
                })
            }) || within_ids(wt, &path_from_bytes(path), &copy_ids);
            let on_disk = wt.join(path_from_bytes(path));
            // A symlink's blob is its target, so it is checked against the
            // copied files too.
            let matched = copied_blobs.contains(new_id)
                || fingerprinted(new_id)
                || (!*link && copies.holds(&on_disk));
            if by_case || matched {
                moved.push((path, format!("{old_mode} {old_id}")));
                continue;
            }
            if (*link && !moved_links.is_empty()) || (!*link && !lf_digests.is_empty()) {
                by_digest.push(i);
            }
            if !*link
                && (!fingerprints.is_empty() || !lf_digests.is_empty())
                && std::fs::symlink_metadata(&on_disk)
                    .is_ok_and(|m| m.is_file() && m.len() >= MIN_MATCH_BYTES)
            {
                unfiltered.push((i, on_disk));
            }
        }
        if !unfiltered.is_empty() {
            let paths: Vec<&PathBuf> = unfiltered.iter().map(|(_, p)| p).collect();
            let ids = hash_files(&paths, &raw);
            for ((i, on_disk), id) in unfiltered.iter().zip(ids) {
                // The file's bytes, before any filter at staging, against
                // the copies' blobs and the LF forms of CRLF copies.
                let converted = || {
                    !lf_digests.is_empty()
                        && file_digest(on_disk)
                            .is_some_and(|d| lf_digests.binary_search(&d).is_ok())
                };
                if !taken[*i] && (id.is_some_and(|id| fingerprinted(&id)) || converted()) {
                    taken[*i] = true;
                    let (path, old_mode, old_id, _, _) = &entries[*i];
                    moved.push((path, format!("{old_mode} {old_id}")));
                }
            }
        }
        // The staged bytes themselves: a CRLF copy staged or checked out
        // in LF form, or a moved copied symlink (whose blob is its target,
        // whatever is on disk).
        if !by_digest.is_empty() {
            let ids: Vec<&str> = by_digest.iter().map(|i| entries[*i].3.as_str()).collect();
            let digests = blob_digests(&ids, &raw).map_err(|e| {
                internal(format!(
                    "could not read staged files to check them against worktree_copy: {e}"
                ))
            })?;
            for i in &by_digest {
                let (path, old_mode, old_id, new_id, link) = &entries[*i];
                let Some(d) = digests.get(new_id) else {
                    continue;
                };
                let hit = if *link {
                    moved_links.contains(d.as_str())
                } else {
                    lf_digests.binary_search(d).is_ok()
                };
                if hit && !taken[*i] {
                    taken[*i] = true;
                    moved.push((path, format!("{old_mode} {old_id}")));
                }
            }
        }
        if !moved.is_empty() {
            // Exact entries through stdin, not pathspecs: nothing below a
            // path is touched, no command line grows, and path bytes are
            // kept. An old mode of zero takes the path out of the index.
            let mut info = Vec::new();
            for (path, entry) in &moved {
                info.extend_from_slice(entry.as_bytes());
                info.push(b'\t');
                info.extend_from_slice(path);
                info.push(0);
            }
            raw(&["update-index", "-z", "--index-info"], Some(&info))
                .map_err(|e| fail("git update-index failed", e))?;
        }
        left_out_copies_elsewhere = moved
            .iter()
            .map(|(p, _)| String::from_utf8_lossy(p).into_owned())
            .collect();
    }
    // Leave out links into the caller's .git, home directory and so on, so
    // taking the result cannot create them: a new one is unstaged, a
    // changed tracked entry goes back to its base version. Fails closed: an
    // error, or a link still staged afterwards, stops the collection.
    let check = || {
        unsafe_symlinks(&run_raw, &start.base, root)
            .map_err(|e| fail("could not check the symlinks", e))
    };
    let LinkCheck {
        flagged: unsafe_links,
        unresolved: unresolved_links,
    } = check()?;
    for link in &unsafe_links {
        let args: Vec<&str> = if link.in_base {
            vec![
                "--literal-pathspecs",
                "reset",
                "-q",
                &start.base,
                "--",
                &link.path,
            ]
        } else {
            vec![
                "--literal-pathspecs",
                "rm",
                "--cached",
                "-q",
                "--",
                &link.path,
            ]
        };
        run_wt(&args, &[]).map_err(|e| fail("could not leave out a symlink", e))?;
    }
    if !unsafe_links.is_empty() && !check()?.flagged.is_empty() {
        return Err(fail(
            "could not leave out a symlink",
            "it was still staged".to_string(),
        ));
    }
    let removed_symlinks: Vec<String> = unsafe_links.into_iter().map(|l| l.path).collect();
    let tree = run_wt(&["write-tree"], &[])
        .map(|tree| tree.trim().to_string())
        .map_err(|e| fail("git write-tree failed", e))?;
    let tree_of = |commit: &str| {
        git_line(
            root,
            &["rev-parse", "--verify", &format!("{commit}^{{tree}}")],
            &[],
        )
        .map_err(|e| fail("git rev-parse failed", e))
    };
    let head_tree = tree_of(&head)?;
    let commit_tree = |tree: &str, parents: &[&str], message: &str| {
        let mut args = vec!["commit-tree", tree];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        args.extend(["-m", message]);
        git(root, &args, &SNAPSHOT_IDENTITY)
            .map(|commit| commit.trim().to_string())
            .map_err(|e| fail("git commit-tree failed", e))
    };
    let result = if squash {
        commit_tree(&tree, &[&start.base], message)?
    } else if tree != head_tree {
        // On the captured `HEAD`, as a commit in the worktree would be,
        // with the other side of a merge the run left pending.
        let mut parents = vec![head.as_str()];
        parents.extend(merge_heads.iter().map(String::as_str));
        commit_tree(&tree, &parents, message)?
    } else {
        head.clone()
    };
    // What the result does not hold. Content staged and then changed
    // again is in the index alone: `git add -A` stages over it.
    let real = scratch.join(INDEX_REAL);
    let run_index = |index: &Path, args: &[&str], input: Option<&[u8]>| {
        let envs = worktree_env(start, index);
        let envs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        git_raw(wt, args, &envs, input)
    };
    let mut source_parents = vec![head.clone()];
    let mut needs_source = snapshot.files != tree || (squash && head != start.base);
    match run_index(&real, &["write-tree"], None) {
        Ok(staged) => {
            let staged = String::from_utf8_lossy(&staged).trim().to_string();
            if staged != head_tree && staged != snapshot.files {
                source_parents.push(commit_tree(&staged, &[&head], "staged")?);
                needs_source = true;
            }
        }
        // Unmerged entries have no tree. Their versions come from the
        // commits being merged, which are kept as parents; the entries
        // that are merged are kept as a tree.
        Err(_) => {
            let heads = pending_heads(
                start,
                &[
                    "MERGE_HEAD",
                    "CHERRY_PICK_HEAD",
                    "REVERT_HEAD",
                    "REBASE_HEAD",
                ],
            );
            if heads.is_empty() {
                return Err(internal(
                    "the worktree's index holds unmerged entries, and the commits they come \
                     from are not known, so what is staged cannot be kept"
                        .to_string(),
                ));
            }
            let staged_index = scratch.join(INDEX_STAGED);
            copy_index(&real, &staged_index)
                .map_err(|e| fail("could not copy the index", e.to_string()))?;
            let unmerged = run_index(&staged_index, &["ls-files", "--unmerged", "-z"], None)
                .map_err(|e| fail("git ls-files failed", e))?;
            let mut paths: Vec<&[u8]> = unmerged
                .split(|b| *b == 0)
                .filter_map(|entry| entry.splitn(2, |b| *b == b'\t').nth(1))
                .collect();
            paths.dedup();
            let mut input = Vec::new();
            for path in paths {
                input.extend_from_slice(path);
                input.push(0);
            }
            run_index(
                &staged_index,
                &["update-index", "--force-remove", "-z", "--stdin"],
                Some(&input),
            )
            .map_err(|e| fail("git update-index failed", e))?;
            let staged = run_index(&staged_index, &["write-tree"], None)
                .map_err(|e| fail("git write-tree failed", e))?;
            let staged = String::from_utf8_lossy(&staged).trim().to_string();
            source_parents.push(commit_tree(&staged, &[&head], "staged")?);
            source_parents.extend(heads);
            needs_source = true;
        }
    }
    // The other side of a pending merge, where the result does not have
    // it as a parent.
    for other in &merge_heads {
        if !source_parents.contains(other) {
            source_parents.push(other.clone());
        }
        needs_source = needs_source || squash || tree == head_tree;
    }
    let source = if needs_source {
        let parents: Vec<&str> = source_parents.iter().map(String::as_str).collect();
        Some(commit_tree(
            &snapshot.files,
            &parents,
            &format!("{message} (source)"),
        )?)
    } else {
        None
    };
    let changed_files = delegate_changed_paths(root, &start.base, &result)
        .map_err(|e| fail("git diff failed", e))?;
    let changes = DelegateChanges {
        removed_git_entries,
        removed_symlinks,
        unresolved_links,
        left_out_under_copies,
        left_out_copies_elsewhere,
        ..DelegateChanges::default()
    };
    if changed_files.is_empty() {
        return Ok(DelegateCapture {
            snapshot,
            commit: None,
            source,
            off_base: !on_base,
            changes,
        });
    }
    let stat = git_line(root, &["diff", "--shortstat", &start.base, &result], &[])
        .map_err(|e| fail("git diff --shortstat failed", e))?;
    Ok(DelegateCapture {
        snapshot,
        commit: Some(result.clone()),
        source,
        off_base: !on_base,
        changes: DelegateChanges {
            head: Some(result),
            changed_files,
            stat,
            squashed: own_commits_touch_links || own_history,
            ..changes
        },
    })
}

/// After a delegate run: capture everything left in the worktree as a
/// commit ([`capture_delegate`]), create `branch` at it, and write the
/// diff from `start.base` to `diff_path`. Commits the backend made itself
/// are kept. The branch is created only: one that exists is an error and
/// is left as it is.
pub fn collect_delegate(
    start: &DelegateStart,
    branch: &str,
    message: &str,
    diff_path: &Path,
) -> Result<DelegateChanges, ErrorInfo> {
    let (changes, patch_error) =
        collect_delegate_with_patch_status(start, branch, message, diff_path)?;
    match patch_error {
        Some(error) => Err(error),
        None => Ok(changes),
    }
}

/// Collect a delegate result and report a patch write failure alongside the
/// branch and commit. When saving fails, `diff_bytes` is zero.
pub fn collect_delegate_with_patch_status(
    start: &DelegateStart,
    branch: &str,
    message: &str,
    diff_path: &Path,
) -> Result<(DelegateChanges, Option<ErrorInfo>), ErrorInfo> {
    let scratch = diff_path.with_file_name("collect");
    let capture = capture_delegate(start, message, &scratch)?;
    let mut changes = capture.changes;
    let Some(head) = capture.commit else {
        let _ = std::fs::write(diff_path, "");
        return Ok((changes, None));
    };
    create_ref(&start.repo_root, &format!("refs/heads/{branch}"), &head)
        .map_err(|e| internal(format!("could not create the branch: {e}")))?;
    changes.branch = Some(branch.to_string());
    let patch = write_delegate_patch(start, &head, diff_path);
    changes.diff_bytes = patch.as_ref().copied().unwrap_or(0);
    Ok((changes, patch.err()))
}

/// Write the patch from a delegate job's base to `commit`, and return its
/// size.
pub fn write_delegate_patch(
    start: &DelegateStart,
    commit: &str,
    diff_path: &Path,
) -> Result<u64, ErrorInfo> {
    write_diff(&start.repo_root, &start.base, commit, diff_path, true)
}

/// Create the ref `name` at `commit`, only if no ref of that name exists:
/// a compare-and-swap against no value, never following a symbolic ref.
/// A ref that exists is never moved.
pub fn create_ref(root: &Path, name: &str, commit: &str) -> Result<(), String> {
    git(
        root,
        &["update-ref", "--no-deref", "--", name, commit, ""],
        &[],
    )
    .map(drop)
}

/// The commit the ref `name` points at, `None` when there is no such ref.
pub fn ref_commit(root: &Path, name: &str) -> Option<String> {
    git_line(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{name}^{{commit}}"),
        ],
        &[],
    )
    .ok()
    .filter(|commit| !commit.is_empty())
}

/// Write the objects of `wants` that the commit `base` does not reach to
/// a pack file `<dir>/<name>-<id>.pack`, check it, and return its path: a
/// copy of a delegate result that does not depend on any ref.
pub fn save_recovery_pack(
    root: &Path,
    dir: &Path,
    name: &str,
    wants: &[&str],
    base: &str,
) -> Result<PathBuf, String> {
    let mut input = String::new();
    for want in wants {
        input.push_str(want);
        input.push('\n');
    }
    input.push_str(&format!("^{base}\n"));
    let prefix = dir.join(name);
    let prefix_text = prefix.to_string_lossy().into_owned();
    let id = git_raw(
        root,
        &["pack-objects", "--revs", "-q", &prefix_text],
        &[],
        Some(input.as_bytes()),
    )?;
    let id = String::from_utf8_lossy(&id).trim().to_string();
    if id.is_empty() {
        return Err("git pack-objects named no pack".to_string());
    }
    let pack = dir.join(format!("{name}-{id}.pack"));
    verify_recovery_pack(root, &pack, wants)?;
    Ok(pack)
}

/// Check a pack made by [`save_recovery_pack`]: it is whole, and holds
/// each of `wants`.
pub fn verify_recovery_pack(root: &Path, pack: &Path, wants: &[&str]) -> Result<(), String> {
    let index = pack.with_extension("idx");
    if !pack.is_file() || !index.is_file() {
        return Err(format!("{} is missing", pack.display()));
    }
    let listing = git(
        root,
        &["verify-pack", "-v", "--", &index.to_string_lossy()],
        &[],
    )?;
    let held: HashSet<&str> = listing
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    match wants.iter().find(|want| !held.contains(**want)) {
        Some(missing) => Err(format!("{} does not hold {missing}", pack.display())),
        None => Ok(()),
    }
}

/// Remove a delegate worktree whose content was captured as `expect`,
/// only if it still holds exactly that. The worktree is first moved to
/// `holding`, a path nothing else knows, and compared again there, so a
/// write that came in by its path after the first comparison is seen. On
/// any difference the worktree is put back and kept.
///
/// A process that holds a directory inside it open can still write after
/// the move; that cannot be seen from here.
pub fn remove_captured_worktree(
    start: &DelegateStart,
    expect: &DelegateSnapshot,
    scratch: &Path,
    holding: &Path,
) -> Result<(), String> {
    let now = delegate_snapshot(start, scratch).map_err(|e| e.message)?;
    if now != *expect {
        return Err("the worktree changed after it was collected".to_string());
    }
    if holding.exists() {
        return Err(format!("{} is in the way", holding.display()));
    }
    std::fs::rename(&start.worktree, holding)
        .map_err(|e| format!("could not move the worktree aside: {e}"))?;
    let moved = DelegateStart {
        worktree: holding.to_path_buf(),
        ..start.clone()
    };
    let same = delegate_snapshot(&moved, scratch).is_ok_and(|after| after == *expect);
    if !same {
        return match std::fs::rename(holding, &start.worktree) {
            Ok(()) => Err("the worktree changed while it was being removed".to_string()),
            Err(e) => Err(format!(
                "the worktree changed while it was being removed, and is now at {} ({e})",
                holding.display()
            )),
        };
    }
    std::fs::remove_dir_all(holding)
        .map_err(|e| format!("could not remove {}: {e}", holding.display()))?;
    let _ = git(&start.repo_root, &["worktree", "prune"], &[]);
    Ok(())
}

/// The changes on a branch collection made before, for a server that
/// went away after making `branch` but before writing its patch or result:
/// the changed files, stat and patch from `start.base` to the branch tip.
pub fn branch_changes(
    start: &DelegateStart,
    branch: &str,
    diff_path: &Path,
) -> Result<DelegateChanges, ErrorInfo> {
    let root = &start.repo_root;
    let head = resolve_commit(root, &format!("refs/heads/{branch}"))
        .ok_or_else(|| internal(format!("{branch} does not name a commit")))?;
    let changed_files = delegate_changed_paths(root, &start.base, &head)
        .map_err(|e| internal(format!("git diff failed: {e}")))?;
    let stat = git_line(root, &["diff", "--shortstat", &start.base, &head], &[])
        .map_err(|e| internal(format!("git diff --shortstat failed: {e}")))?;
    let diff_bytes = write_diff(root, &start.base, &head, diff_path, true)?;
    Ok(DelegateChanges {
        branch: Some(branch.to_string()),
        head: Some(head),
        changed_files,
        stat,
        diff_bytes,
        ..DelegateChanges::default()
    })
}

/// Paths in a delegate patch, including both spellings of a renamed path.
pub fn delegate_changed_paths(root: &Path, base: &str, head: &str) -> Result<Vec<String>, String> {
    let names = git(
        root,
        &["diff", "--name-only", "-z", "--no-renames", base, head],
        &[],
    )?;
    Ok(names
        .split('\0')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect())
}

/// Whether distinct paths have the same spelling after folding their case.
pub fn paths_differ_only_by_case<'a>(paths: impl IntoIterator<Item = &'a str>) -> bool {
    let mut spellings = HashMap::new();
    paths.into_iter().any(|path| {
        spellings
            .insert(path.to_lowercase(), path)
            .is_some_and(|previous| previous != path)
    })
}

/// Limits on one job's `worktree_copy`.
const COPY_MAX_FILES: usize = 200_000;
const COPY_MAX_TIME: std::time::Duration = std::time::Duration::from_secs(120);

/// Check `worktree_copy` paths before anything runs: each is relative to
/// `workspace`, stays inside it after symlinks are resolved, and names no
/// `.git` entry. Returns the requested paths relative to the repository
/// root, and the ones that do not exist.
/// A relative path as git spells it: `/` between components. Only
/// Windows separates with `\\`; on Unix it is a filename character.
fn git_spelling(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s.into_owned()
    }
}

/// A path git printed, as the platform spells it: raw bytes on Unix.
fn path_from_bytes(p: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(p))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(p).into_owned())
    }
}

/// Runs git in the worktree with raw input and output.
type RawGit<'a> = dyn Fn(&[&str], Option<&[u8]>) -> Result<Vec<u8>, String> + 'a;

/// The regular files a delegate job copied, as they are in the caller's
/// tree now, by size: walked the way `copy_ignored` copies (an asked-for
/// path is followed, links below it are not, `.git` entries are skipped),
/// at most [`COPY_MAX_FILES`]. Empty files are left out: an empty copy
/// would match every empty file. A copy under [`MIN_MATCH_BYTES`] counts
/// only if its own copy in the worktree is gone or changed (the run moved
/// or rewrote it): short content such as `1` or a version string is too
/// likely to be the run's own work (#329).
struct CopiedFiles(std::collections::HashMap<u64, Vec<PathBuf>>);

/// Below this size, a copy's content is matched elsewhere only when the
/// run moved or changed the copy itself.
const MIN_MATCH_BYTES: u64 = 16;

impl CopiedFiles {
    fn scan(root: &Path, wt: &Path, copied: &[PathBuf]) -> Self {
        let mut files = Self(Default::default());
        let mut seen = 0;
        for p in copied {
            files.walk(root, wt, &root.join(p), true, &mut seen);
        }
        files
    }

    /// Depth first, in directory order, as `copy_dir` copies.
    fn walk(&mut self, root: &Path, wt: &Path, p: &Path, top: bool, seen: &mut usize) {
        if *seen >= COPY_MAX_FILES {
            return;
        }
        let meta = if top {
            std::fs::metadata(p)
        } else {
            std::fs::symlink_metadata(p)
        };
        let Ok(meta) = meta else { return };
        if meta.is_file() {
            *seen += 1;
            // Changed unless the worktree still has a regular file there,
            // reached through no symlink, with the same bytes. A link or
            // special file in its place counts as changed and is not
            // read: a FIFO would block.
            let moved = || {
                let Ok(rel) = p.strip_prefix(root) else {
                    return true;
                };
                let mut at = wt.to_path_buf();
                for c in rel.components() {
                    at.push(c);
                    match std::fs::symlink_metadata(&at) {
                        Ok(m) if !m.file_type().is_symlink() => {}
                        _ => return true,
                    }
                }
                let regular = std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_file());
                !(regular && same_bytes(&at, p).unwrap_or(false))
            };
            if meta.len() >= MIN_MATCH_BYTES || (meta.len() > 0 && moved()) {
                self.0.entry(meta.len()).or_default().push(p.to_path_buf());
            }
        } else if meta.is_dir()
            && let Ok(entries) = std::fs::read_dir(p)
        {
            for e in entries.flatten() {
                if !e.file_name().eq_ignore_ascii_case(".git") {
                    self.walk(root, wt, &e.path(), false, seen);
                }
            }
        }
    }

    /// git's blob ids, unfiltered, of the copied files whose size is that
    /// of one of `staged` (blob ids), so only likely matches are hashed.
    fn blob_ids<'a>(
        &self,
        staged: impl Iterator<Item = &'a str>,
        raw: &RawGit,
    ) -> std::collections::HashSet<String> {
        let mut ids = std::collections::HashSet::new();
        let query: String = staged
            .filter(|id| id.bytes().any(|b| b != b'0'))
            .map(|id| format!("{id}\n"))
            .collect();
        if query.is_empty() || self.0.is_empty() {
            return ids;
        }
        let Ok(out) = raw(&["cat-file", "--batch-check"], Some(query.as_bytes())) else {
            return ids;
        };
        // `<id> <type> <size>` per line.
        let sizes: std::collections::HashSet<u64> = String::from_utf8_lossy(&out)
            .lines()
            .filter_map(|l| l.rsplit(' ').next()?.parse().ok())
            .collect();
        let paths: Vec<&PathBuf> = sizes
            .iter()
            .filter_map(|s| self.0.get(s))
            .flatten()
            .collect();
        ids.extend(hash_files(&paths, raw).into_iter().flatten());
        ids
    }

    /// Whether the regular file at `path` has the bytes of a copied file.
    /// Compares bytes as they are on disk, before any filter git applies
    /// when staging.
    fn holds(&self, path: &Path) -> bool {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return false;
        };
        let Some(same_size) = self.0.get(&meta.len()).filter(|_| meta.is_file()) else {
            return false;
        };
        same_size
            .iter()
            .any(|c| same_bytes(path, c).unwrap_or(false))
    }
}

/// Paths per `hash-object --stdin-paths` call.
const HASH_BATCH: usize = 1000;

/// git's blob ids, unfiltered, of `paths`, one per path in order (None
/// where it could not be hashed), in batches of [`HASH_BATCH`] given
/// C-quoted on stdin, so any path bytes pass. Only a batch git fails (an
/// unreadable file) is hashed again, one path at a time.
fn hash_files(paths: &[&PathBuf], raw: &RawGit) -> Vec<Option<String>> {
    let hash = |chunk: &[&PathBuf]| -> Option<Vec<String>> {
        let mut input = Vec::new();
        for p in chunk {
            input.extend(c_quote(p));
            input.push(b'\n');
        }
        let out = raw(
            &["hash-object", "--no-filters", "--stdin-paths"],
            Some(&input),
        )
        .ok()?;
        Some(
            String::from_utf8_lossy(&out)
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect(),
        )
    };
    let mut ids = Vec::new();
    for chunk in paths.chunks(HASH_BATCH) {
        match hash(chunk).filter(|batch| batch.len() == chunk.len()) {
            Some(batch) => ids.extend(batch.into_iter().map(Some)),
            None => {
                for p in chunk {
                    ids.push(hash(std::slice::from_ref(p)).and_then(|mut one| one.pop()));
                }
            }
        }
    }
    ids
}

/// `path` C-quoted as git reads it on stdin: every byte outside printable
/// ASCII, and `"` and `\\`, escaped.
fn c_quote(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()).to_vec();
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().into_owned().into_bytes();
    let mut out = vec![b'"'];
    for b in bytes {
        match b {
            b'"' | b'\\' => out.extend([b'\\', b]),
            0x20..=0x7e => out.push(b),
            _ => out.extend(format!("\\{b:03o}").into_bytes()),
        }
    }
    out.push(b'"');
    out
}

/// Largest copied file read for line endings when fingerprinting.
const FINGERPRINT_READ_MAX: u64 = 8 * 1024 * 1024;

/// A symlink `copy_ignored` copied.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CopiedLink {
    /// Where, relative to the worktree, as path bytes: any name, kept as
    /// it is.
    pub path: Vec<u8>,
    /// sha256 of its target's bytes. The target itself is not kept: it can
    /// be sensitive.
    pub target_digest: String,
}

/// What [`copy_fingerprints`] records of the copies.
#[derive(Debug, Default)]
pub struct CopyFingerprints {
    /// git's blob ids, unfiltered, of the copied regular files.
    pub blobs: Vec<String>,
    /// Each copied symlink.
    pub links: Vec<CopiedLink>,
    /// sha256 of the LF form of each copied file with CRLF line endings.
    pub lf_digests: Vec<String>,
    /// Copies that could not be fingerprinted.
    pub warnings: Vec<String>,
}

/// `path`'s bytes: on Unix as they are, elsewhere as UTF-8.
fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()).to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Device and inode of the entry at `rel` in `wt`, reached through real
/// directories only, if it is a directory or a file with one link: an
/// identity no other name can share but by the filesystem folding names.
fn entry_id(wt: &Path, rel: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mut at = wt.to_path_buf();
        let parts: Vec<_> = rel.components().collect();
        let mut meta = None;
        for (i, part) in parts.iter().enumerate() {
            at.push(part);
            let m = std::fs::symlink_metadata(&at).ok()?;
            if m.file_type().is_symlink() || (i + 1 < parts.len() && !m.is_dir()) {
                return None;
            }
            meta = Some(m);
        }
        let m = meta?;
        (m.is_dir() || (m.is_file() && m.nlink() == 1)).then(|| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = (wt, rel);
        None
    }
}

/// Whether `rel` in `wt`, or a directory on the way to it, is one of
/// `ids` ([`entry_id`]): the same entry under whatever name the filesystem
/// folds to.
fn within_ids(wt: &Path, rel: &Path, ids: &std::collections::HashSet<(u64, u64)>) -> bool {
    if ids.is_empty() {
        return false;
    }
    let mut prefix = PathBuf::new();
    for part in rel.components() {
        prefix.push(part);
        match entry_id(wt, &prefix) {
            Some(id) if ids.contains(&id) => return true,
            Some(_) => {}
            None => return false,
        }
    }
    false
}

/// sha256 of the bytes of the regular file at `path`, if it is at most
/// [`FINGERPRINT_READ_MAX`] long.
fn file_digest(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > FINGERPRINT_READ_MAX {
        return None;
    }
    std::fs::read(path).ok().map(|b| sha256_hex(&b))
}

/// sha256 of the LF form of the file at `path` if it has CRLF line endings
/// and is at most [`FINGERPRINT_READ_MAX`] long; None otherwise. One file is
/// held at a time.
fn lf_digest(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > FINGERPRINT_READ_MAX {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if !bytes.windows(2).any(|w| w == b"\r\n") {
        return None;
    }
    let mut converted = Vec::with_capacity(bytes.len());
    let mut it = bytes.iter().peekable();
    while let Some(&b) = it.next() {
        if !(b == b'\r' && it.peek() == Some(&&b'\n')) {
            converted.push(b);
        }
    }
    Some(sha256_hex(&converted))
}

/// sha256 of the content of each blob in `ids` at most
/// [`FINGERPRINT_READ_MAX`] long, by id: sizes first, then contents in
/// batches of at most 64 MiB, so memory stays bounded.
fn blob_digests(
    ids: &[&str],
    raw: &RawGit,
) -> Result<std::collections::HashMap<String, String>, String> {
    const BATCH_BYTES: u64 = 64 * 1024 * 1024;
    let mut out = std::collections::HashMap::new();
    let mut input = Vec::new();
    for id in ids {
        input.extend_from_slice(id.as_bytes());
        input.push(b'\n');
    }
    let sizes = raw(
        &[
            "cat-file",
            "--batch-check=%(objectname) %(objecttype) %(objectsize)",
        ],
        Some(&input),
    )?;
    let mut batches: Vec<(Vec<u8>, u64)> = vec![(Vec::new(), 0)];
    let mut seen = std::collections::HashSet::new();
    for line in String::from_utf8_lossy(&sizes).lines() {
        let mut f = line.split(' ');
        let (Some(id), Some("blob"), Some(size)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let Ok(size) = size.parse::<u64>() else {
            continue;
        };
        if size > FINGERPRINT_READ_MAX || !seen.insert(id.to_string()) {
            continue;
        }
        let last = batches.last_mut().expect("one batch");
        if last.1 + size > BATCH_BYTES && !last.0.is_empty() {
            batches.push((Vec::new(), 0));
        }
        let last = batches.last_mut().expect("one batch");
        last.0.extend_from_slice(id.as_bytes());
        last.0.push(b'\n');
        last.1 += size;
    }
    for (input, _) in batches.iter().filter(|b| !b.0.is_empty()) {
        let bytes = raw(&["cat-file", "--batch"], Some(input))?;
        // Each object: "<id> <type> <size>\n", the content, "\n".
        let mut rest: &[u8] = &bytes;
        while let Some(nl) = rest.iter().position(|b| *b == b'\n') {
            let header = String::from_utf8_lossy(&rest[..nl]).into_owned();
            let mut f = header.split(' ');
            let (Some(id), Some(_), Some(Ok(size))) =
                (f.next(), f.next(), f.next().map(|s| s.parse::<usize>()))
            else {
                return Err(format!("unexpected cat-file output: {header}"));
            };
            let start = nl + 1;
            let Some(content) = rest.get(start..start + size) else {
                return Err("cat-file output ended early".to_string());
            };
            out.insert(id.to_string(), sha256_hex(content));
            rest = rest.get(start + size + 1..).unwrap_or_default();
        }
    }
    Ok(out)
}

/// The target of the symlink at `rel` in `wt`, reached through real
/// directories only: None if anything on the way, or the entry itself,
/// is not as copied.
fn link_target_at(wt: &Path, rel: &Path) -> Option<Vec<u8>> {
    let mut at = wt.to_path_buf();
    let parts: Vec<_> = rel.components().collect();
    for (i, part) in parts.iter().enumerate() {
        at.push(part);
        let meta = std::fs::symlink_metadata(&at).ok()?;
        let last = i + 1 == parts.len();
        if last != meta.file_type().is_symlink() {
            return None;
        }
    }
    std::fs::read_link(&at).ok().map(|t| path_bytes(&t))
}

/// Fingerprints of what `copy_ignored` wrote for `copied` in `start`'s
/// worktree, taken when copying, so collection can recognize a copy's
/// content elsewhere after the caller changed or removed the original
/// (#323). Regular files at least 16 bytes long get their blob id, and a
/// CRLF file also the digest of its LF form, as git may store or check it
/// out converted. Symlinks get their target's digest, which matches a
/// staged symlink only once the copy at its own path is gone or changed.
/// Digests are computed here, so no copied content is written elsewhere.
pub fn copy_fingerprints(start: &DelegateStart, copied: &[PathBuf]) -> CopyFingerprints {
    fn walk(p: &Path, files: &mut Vec<PathBuf>, links: &mut Vec<PathBuf>, over: &mut usize) {
        let Ok(meta) = std::fs::symlink_metadata(p) else {
            return;
        };
        if meta.file_type().is_symlink() {
            if links.len() < COPY_MAX_FILES {
                links.push(p.to_path_buf());
            } else {
                *over += 1;
            }
        } else if meta.is_file() {
            if meta.len() >= MIN_MATCH_BYTES {
                if files.len() < COPY_MAX_FILES {
                    files.push(p.to_path_buf());
                } else {
                    *over += 1;
                }
            }
        } else if meta.is_dir()
            && let Ok(entries) = std::fs::read_dir(p)
        {
            for e in entries.flatten() {
                walk(&e.path(), files, links, over);
            }
        }
    }
    let (mut files, mut links, mut over) = (Vec::new(), Vec::new(), 0);
    for rel in copied {
        walk(&start.worktree.join(rel), &mut files, &mut links, &mut over);
    }
    let raw = |args: &[&str], input: Option<&[u8]>| git_raw(&start.repo_root, args, &[], input);
    let mut out = CopyFingerprints::default();
    let mut missed: Vec<&PathBuf> = Vec::new();
    let refs: Vec<&PathBuf> = files.iter().collect();
    for (path, id) in files.iter().zip(hash_files(&refs, &raw)) {
        match id {
            Some(id) => out.blobs.push(id),
            None => missed.push(path),
        }
    }
    out.lf_digests = files.iter().filter_map(|p| lf_digest(p)).collect();
    for link in &links {
        let target = std::fs::read_link(link).ok();
        match (target, link.strip_prefix(&start.worktree)) {
            (Some(target), Ok(rel)) => out.links.push(CopiedLink {
                path: path_bytes(rel),
                target_digest: sha256_hex(&path_bytes(&target)),
            }),
            _ => missed.push(link),
        }
    }
    out.blobs.sort();
    out.blobs.dedup();
    out.lf_digests.sort();
    out.lf_digests.dedup();
    if !missed.is_empty() || over > 0 {
        let shown: Vec<String> = missed
            .iter()
            .take(20)
            .map(|p| {
                let rel = p.strip_prefix(&start.worktree).unwrap_or(p);
                format!("`{}`", rel.display())
            })
            .collect();
        let more = (missed.len() + over).saturating_sub(shown.len());
        out.warnings.push(format!(
            "{} copied entries could not be fingerprinted, so a copy of one moved to another \
             path is not recognized by its fingerprint (a file still is while its original is \
             unchanged; a symlink is not): {}{}",
            missed.len() + over,
            shown.join(", "),
            if more > 0 {
                format!(", and {more} more")
            } else {
                String::new()
            }
        ));
    }
    out
}

/// Bytes of copied paths per git call at collection, well under Windows'
/// 32,767-character command line.
const COPIED_PATH_BYTES_PER_CALL: usize = 8 * 1024;

/// The most `.worktreeinclude` matches a delegate job copies.
pub const MAX_WORKTREE_INCLUDE: usize = 1000;

/// The untracked paths the repository's `.worktreeinclude` matches,
/// relative to `workspace` (matches outside it are left out), and
/// warnings. A wholly matched directory is one entry and is not walked.
/// No file, no matches; a file git cannot read is a warning. Matches in
/// `skip` (paths the call copies anyway) are left out before the cap.
pub fn worktree_include(
    workspace: &Path,
    skip: &[String],
) -> Result<(Vec<String>, Vec<String>), ErrorInfo> {
    let root = repo_root(workspace)?;
    let file = root.join(".worktreeinclude");
    if !file.is_file() {
        return Ok((Vec::new(), Vec::new()));
    }
    let exclude = format!("--exclude-from={}", file.display());
    let raw = match git_raw(
        &root,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            &exclude,
            "--directory",
        ],
        &[],
        None,
    ) {
        Ok(raw) => raw,
        // Gone since the check, or unreadable: copy what was asked for.
        Err(e) => {
            let warning = if file.is_file() {
                vec![format!(
                    ".worktreeinclude could not be read, so nothing it lists was copied: {e}"
                )]
            } else {
                Vec::new()
            };
            return Ok((Vec::new(), warning));
        }
    };
    // git lists a directory that holds a match as well as the match; keep
    // a directory only when nothing inside it is listed, so it matched as
    // a whole. Sorted, a directory's entries come right after it. Done on
    // the bytes, so an entry that is not UTF-8 still counts.
    let mut listed: Vec<&[u8]> = raw.split(|b| *b == 0).filter(|s| !s.is_empty()).collect();
    listed.sort();
    let mut warnings = Vec::new();
    let mut entries: Vec<String> = Vec::new();
    for (i, e) in listed.iter().enumerate() {
        if e.ends_with(b"/") && listed.get(i + 1).is_some_and(|next| next.starts_with(e)) {
            continue;
        }
        match std::str::from_utf8(e) {
            Ok(s) => entries.push(s.to_string()),
            Err(_) => warnings.push(format!(
                ".worktreeinclude match `{}` is not UTF-8 and was not copied",
                String::from_utf8_lossy(e)
            )),
        }
    }
    let root_c = std::fs::canonicalize(&root).unwrap_or(root);
    let ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let ws_in_repo = ws
        .strip_prefix(&root_c)
        .unwrap_or(Path::new(""))
        .to_path_buf();
    let mut out: Vec<(usize, std::borrow::Cow<str>)> = Vec::new();
    for e in &entries {
        // git writes `/` on every platform, which `Path` reads there too.
        let path = Path::new(e.trim_end_matches('/'));
        let Ok(rel) = path.strip_prefix(&ws_in_repo) else {
            if !ws_in_repo.as_os_str().is_empty() && ws_in_repo.starts_with(path) {
                warnings.push(format!(
                    "the workspace is inside the .worktreeinclude match `{e}`, which was not copied"
                ));
            }
            continue;
        };
        if rel.as_os_str().is_empty() {
            warnings.push(format!(
                "the workspace is the .worktreeinclude match `{e}`, which was not copied"
            ));
            continue;
        }
        let rel_s = rel.to_string_lossy();
        if skip.iter().any(|s| *s == rel_s) {
            continue;
        }
        let rel_s = match rel_s {
            std::borrow::Cow::Borrowed(_) => {
                // Borrow from `entries`, so dropped matches cost no copy:
                // `strip_prefix` gives a suffix of the path.
                let trimmed = e.trim_end_matches('/');
                std::borrow::Cow::Borrowed(&trimmed[trimmed.len() - rel.as_os_str().len()..])
            }
            owned => std::borrow::Cow::Owned(owned.into_owned()),
        };
        out.push((rel.components().count(), rel_s));
    }
    // Past the cap, the shallowest matches are kept: one broad pattern of
    // deep files should not push out a whole directory such as
    // `node_modules/`. The ones left out are named, so the caller can list
    // them in worktree_copy.
    if out.len() > MAX_WORKTREE_INCLUDE {
        // Stable: equal depths keep path order.
        out.sort_by_key(|(depth, _)| *depth);
        let dropped = &out[MAX_WORKTREE_INCLUDE..];
        // Grouped by directory, smallest groups first, so a match that is
        // alone in its directory is named, not hidden in a count behind
        // the many files that filled the cap (#338).
        let mut groups: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
        for (_, p) in dropped {
            let dir = p.rfind('/').map_or("", |i| &p[..=i]);
            groups.entry(dir).or_default().push(p);
        }
        let mut groups: Vec<(&str, Vec<&str>)> = groups.into_iter().collect();
        groups.sort_by_key(|(_, paths)| paths.len());
        let mut shown: Vec<String> = Vec::new();
        for (dir, paths) in &groups {
            if shown.len() == 20 {
                shown.push(format!("and {} more directories", groups.len() - 20));
                break;
            }
            shown.push(if paths.len() <= 3 {
                paths
                    .iter()
                    .map(|p| format!("`{p}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                let dir = if dir.is_empty() { "./" } else { dir };
                format!("{} paths in `{dir}`", paths.len())
            });
        }
        warnings.push(format!(
            ".worktreeinclude matches more than {MAX_WORKTREE_INCLUDE} paths; the deepest {} \
             were not copied (list any you need in worktree_copy): {}",
            dropped.len(),
            shown.join(", ")
        ));
        out.truncate(MAX_WORKTREE_INCLUDE);
        out.sort_by(|a, b| a.1.cmp(&b.1));
    }
    Ok((
        out.into_iter().map(|(_, p)| p.into_owned()).collect(),
        warnings,
    ))
}

pub fn check_worktree_copy(
    workspace: &Path,
    paths: &[String],
) -> Result<(Vec<PathBuf>, Vec<String>), ErrorInfo> {
    let mut out = Vec::new();
    let mut missing = Vec::new();
    for (p, checked) in check_worktree_copy_each(workspace, paths)? {
        match checked? {
            Some(path) => out.push(path),
            None => missing.push(p),
        }
    }
    Ok((out, missing))
}

/// One `worktree_copy` path checked: relative to the repository root,
/// `None` when it does not exist, or why it is refused.
pub type CopyCheck = Result<Option<PathBuf>, ErrorInfo>;

/// [`check_worktree_copy`] for each path on its own, finding the
/// repository once: the path relative to the repository root, `None` when
/// it does not exist, or why it is refused.
pub fn check_worktree_copy_each(
    workspace: &Path,
    paths: &[String],
) -> Result<Vec<(String, CopyCheck)>, ErrorInfo> {
    let invalid = |p: &str, why: &str| {
        ErrorInfo::new(
            ErrorCode::InvalidArgument,
            format!("worktree_copy `{p}` {why}"),
        )
    };
    let names_git = |path: &Path| {
        path.components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
    };
    let root = repo_root(workspace)?;
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let ws = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let ws_in_repo = ws
        .strip_prefix(&root)
        .unwrap_or(Path::new(""))
        .to_path_buf();
    let check = |p: &str| -> CopyCheck {
        let rel = Path::new(p);
        if p.trim().is_empty() || rel.is_absolute() || rel.has_root() {
            return Err(invalid(p, "must be a path relative to the workspace"));
        }
        if names_git(rel)
            || rel.components().any(|c| {
                !matches!(
                    c,
                    std::path::Component::Normal(_) | std::path::Component::CurDir
                )
            })
        {
            return Err(invalid(p, "may not contain `..` or `.git`"));
        }
        let Ok(real) = std::fs::canonicalize(ws.join(rel)) else {
            return Ok(None);
        };
        match real.strip_prefix(&ws) {
            // Spelled as git spells it: no `./`, no trailing `/`.
            Ok(inside) if !names_git(inside) => Ok(Some(
                ws_in_repo.join(
                    rel.components()
                        .filter(|c| matches!(c, std::path::Component::Normal(_)))
                        .collect::<PathBuf>(),
                ),
            )),
            Ok(_) => Err(invalid(p, "resolves into `.git`")),
            Err(_) => Err(invalid(p, "resolves outside the workspace")),
        }
    };
    Ok(paths.iter().map(|p| (p.clone(), check(p))).collect())
}

/// Copy ignored paths (relative to the repository root) from the
/// repository into a fresh worktree, before the backend starts. A path is
/// copied only when the worktree's own git ignores it, nothing in it is
/// tracked at the base, nothing is at its destination yet, and no existing
/// part of its destination is a symlink. Inside a copied directory only
/// regular files, directories and (on Unix) symlinks are copied.
/// `std::fs::copy` clones where the filesystem supports it. Returns the
/// paths copied and warnings.
///
/// Each source is checked again to resolve inside `workspace`, the
/// directory the call's check used.
pub fn copy_ignored(
    start: &DelegateStart,
    workspace: &Path,
    paths: &[PathBuf],
    from_include: &[PathBuf],
) -> (Vec<PathBuf>, Vec<String>) {
    let repo_real = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let wt = &start.worktree;
    let (git_dir, work_tree) = (
        start.git_dir.to_string_lossy().into_owned(),
        wt.to_string_lossy().into_owned(),
    );
    let envs = [
        ("GIT_DIR", git_dir.as_str()),
        ("GIT_WORK_TREE", work_tree.as_str()),
    ];
    let mut budget = CopyBudget {
        files: 0,
        deadline: std::time::Instant::now() + COPY_MAX_TIME,
        skipped: 0,
    };
    let mut copied = Vec::new();
    let mut warnings = Vec::new();
    for rel in paths {
        let shown = git_spelling(rel);
        // Where the path came from, as warnings name it.
        let source = if from_include.contains(rel) {
            ".worktreeinclude match"
        } else {
            "worktree_copy"
        };
        let src = start.repo_root.join(rel);
        // Inside a directory copied already (a `.worktreeinclude` match
        // under a worktree_copy path), and that copy brought it. One the
        // directory copy left out goes through the checks below.
        if copied
            .iter()
            .any(|c: &PathBuf| rel != c && rel.starts_with(c))
            && std::fs::symlink_metadata(wt.join(rel)).is_ok()
        {
            continue;
        }
        // A directory pattern (`node_modules/`) matches a path that does not
        // exist in the worktree yet only with the trailing slash.
        // `./` keeps a leading `:` from reading as pathspec magic.
        let probe = if src.is_dir() {
            format!("./{shown}/")
        } else {
            format!("./{shown}")
        };
        let ignored = git(wt, &["check-ignore", "-q", "--", &probe], &envs).is_ok();
        let literal: Vec<(&str, &str)> = envs
            .iter()
            .copied()
            .chain([("GIT_LITERAL_PATHSPECS", "1")])
            .collect();
        let tracked = git(wt, &["ls-files", "--", &shown], &literal)
            .map(|out| !out.trim().is_empty())
            .unwrap_or(true);
        if !ignored || tracked {
            // An untracked file of the workspace that include_uncommitted
            // brought in (as part of the snapshot commit) is there already.
            let present = start.includes_uncommitted
                && src.is_file()
                && wt.join(rel).is_file()
                && git(
                    &start.repo_root,
                    &["ls-files", "--", &shown],
                    &[("GIT_LITERAL_PATHSPECS", "1")],
                )
                .is_ok_and(|out| out.trim().is_empty());
            warnings.push(if present {
                format!(
                    "{source} `{shown}` is not ignored at the job's base commit; it is in the worktree already as an uncommitted file"
                )
            } else {
                format!(
                    "{source} `{shown}` is not ignored at the job's base commit, so it was not copied"
                )
            });
            continue;
        }
        // Checked again before anything is made for it: the workspace may have
        // changed since the call's check, and a source or one of its
        // parents swapped for a link must not read from outside (#300).
        if let Err(why) = still_inside(&repo_real, &src) {
            warnings.push(format!("{source} `{shown}` was not copied: {why}"));
            continue;
        }
        let dst = wt.join(rel);
        if let Err(why) = safe_destination(wt, rel) {
            warnings.push(format!("{source} `{shown}` was not copied: {why}"));
            continue;
        }
        if let Some(parent) = dst.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            warnings.push(format!("{source} `{shown}` was not copied: {e}"));
            continue;
        }
        // The requested path itself may be a symlink inside the workspace:
        // copy what it points to, at the requested path.
        let result = match std::fs::metadata(&src) {
            Ok(m) if m.is_dir() => copy_dir(&src, &dst, &mut budget),
            Ok(m) if m.is_file() => budget.file(&src, &dst),
            Ok(_) => Err("not a regular file or directory".to_string()),
            Err(e) => Err(e.to_string()),
        };
        // Recorded only if something was written: a copy that failed before
        // that (a FIFO, say) has nothing to keep out of the result (#323).
        // Left out only when the copy failed and nothing is there for sure.
        let written = result.is_ok()
            || !matches!(
                dst.symlink_metadata(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            );
        if written {
            copied.push(rel.clone());
        }
        if let Err(why) = result {
            let how = if written { "fully copied" } else { "copied" };
            warnings.push(format!("{source} `{shown}` was not {how}: {why}"));
        }
    }
    if budget.skipped > 0 {
        warnings.push(format!(
            "copying skipped {} entries that are not regular files or directories{}",
            budget.skipped,
            if cfg!(unix) {
                ""
            } else {
                " (symlinks and junctions are not copied on this OS)"
            }
        ));
    }
    (copied, warnings)
}

/// Where `src` resolves now must be inside the workspace at `repo_real`
/// (canonical), and not in a `.git` directory.
fn still_inside(repo_real: &Path, src: &Path) -> Result<(), String> {
    let real = std::fs::canonicalize(src).map_err(|e| e.to_string())?;
    let rel = real
        .strip_prefix(repo_real)
        .map_err(|_| "it now resolves outside the workspace".to_string())?;
    if rel
        .components()
        .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
    {
        return Err("it now resolves into a .git directory".to_string());
    }
    Ok(())
}

/// The destination must not exist, and every existing directory on the way
/// to it must be a real directory, not a symlink: secondo copies outside
/// any sandbox. Each existing directory must also have exactly the name
/// given: on a filesystem that ignores case or Unicode form, `SRC` finds
/// `src`, and a copy there lands at a path git sees as `src/...`, which
/// the ignore rule for `SRC/` does not cover, so it would be committed.
fn safe_destination(worktree: &Path, rel: &Path) -> Result<(), String> {
    let mut at = worktree.to_path_buf();
    let parts: Vec<_> = rel
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect();
    for (i, part) in parts.iter().enumerate() {
        let parent = at.clone();
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
            Ok(_) if i + 1 == parts.len() => {
                return Err("something is already at its place in the worktree".to_string());
            }
            Ok(m) if m.file_type().is_symlink() || !m.is_dir() => {
                return Err(format!(
                    "`{}` in the worktree is not a directory",
                    at.display()
                ));
            }
            Ok(_) => {
                let name = part.as_os_str();
                let exact = std::fs::read_dir(&parent)
                    .map_err(|e| e.to_string())?
                    .filter_map(Result::ok)
                    .any(|e| e.file_name() == name);
                if !exact {
                    return Err(format!(
                        "`{}` in the worktree is a directory with a name that differs in case or Unicode form",
                        at.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

struct CopyBudget {
    files: usize,
    deadline: std::time::Instant,
    skipped: usize,
}

impl CopyBudget {
    fn file(&mut self, src: &Path, dst: &Path) -> Result<(), String> {
        if self.files >= COPY_MAX_FILES {
            return Err(format!("stopped after {COPY_MAX_FILES} files"));
        }
        if std::time::Instant::now() > self.deadline {
            return Err(format!("stopped after {} seconds", COPY_MAX_TIME.as_secs()));
        }
        self.files += 1;
        copy_new_file(src, dst).map_err(|e| e.to_string())
    }
}

/// Copy a file to `dst`, which must not exist: an existing entry there,
/// such as a symlink made by an earlier name that differs only in case on a
/// case-insensitive filesystem, is an error rather than written through.
/// Nothing else writes the new worktree while it is copied, so checking
/// first is enough, and `std::fs::copy` keeps cloning where it can.
fn copy_new_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(dst).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} already exists", dst.display()),
        ));
    }
    std::fs::copy(src, dst).map(|_| ())
}

/// Copy a directory into a new one. Every directory and file is created
/// new, so an entry already at the destination fails instead of being
/// followed: two source names that differ only in case land on the same
/// path on a case-insensitive filesystem, and the first may be a symlink.
fn copy_dir(src: &Path, dst: &Path, budget: &mut CopyBudget) -> Result<(), String> {
    std::fs::create_dir(dst).map_err(|e| format!("{}: {e}", dst.display()))?;
    let entries = std::fs::read_dir(src).map_err(|e| e.to_string())?;
    let mut first_error = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.eq_ignore_ascii_case(".git") {
            continue;
        }
        let (from, to) = (entry.path(), dst.join(&name));
        let Ok(kind) = entry.file_type() else {
            budget.skipped += 1;
            continue;
        };
        let result = if kind.is_symlink() {
            copy_link(&from, &to, budget)
        } else if kind.is_dir() {
            copy_dir(&from, &to, budget)
        } else if kind.is_file() {
            budget.file(&from, &to)
        } else {
            // FIFOs, sockets, devices: opening a FIFO would block.
            budget.skipped += 1;
            Ok(())
        };
        if let Err(e) = result {
            let stop = e.starts_with("stopped after");
            first_error.get_or_insert(e);
            if stop {
                break;
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(unix)]
fn copy_link(from: &Path, to: &Path, budget: &mut CopyBudget) -> Result<(), String> {
    // Counted like files, so every copied link can be fingerprinted.
    if budget.files >= COPY_MAX_FILES {
        return Err(format!("stopped after {COPY_MAX_FILES} files"));
    }
    budget.files += 1;
    let target = std::fs::read_link(from).map_err(|e| e.to_string())?;
    std::os::unix::fs::symlink(target, to).map_err(|e| e.to_string())
}

#[cfg(not(unix))]
fn copy_link(_from: &Path, _to: &Path, budget: &mut CopyBudget) -> Result<(), String> {
    budget.skipped += 1;
    Ok(())
}

/// What happened to a delegate branch at cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchPrune {
    /// Deleted.
    Deleted,
    /// Gone already.
    Missing,
    /// A deletion check kept the branch.
    Kept,
    /// The repository could not be read now (an unmounted volume, say);
    /// try again later.
    Unavailable,
}

/// Delete `branch` in the repository at `workspace` if it still points at
/// `commit`. `git branch -D` refuses a branch that a worktree has checked
/// out or is rebasing or bisecting.
pub fn prune_branch(workspace: &Path, branch: &str, commit: &str) -> BranchPrune {
    prune_branch_if(workspace, branch, commit, || true)
}

/// Run the caller's final deletion check after confirming the branch tip.
pub(crate) fn prune_branch_if(
    workspace: &Path,
    branch: &str,
    commit: &str,
    can_delete: impl FnOnce() -> bool,
) -> BranchPrune {
    if !workspace.is_dir() || git(workspace, &["rev-parse", "--git-dir"], &[]).is_err() {
        return BranchPrune::Unavailable;
    }
    let reference = format!("refs/heads/{branch}");
    let Ok(tip) = git(
        workspace,
        &["rev-parse", "--verify", "--quiet", &reference],
        &[],
    ) else {
        return BranchPrune::Missing;
    };
    if tip.trim() != commit || !can_delete() {
        return BranchPrune::Kept;
    }
    match git(workspace, &["branch", "-D", "--", branch], &[]) {
        Ok(_) => BranchPrune::Deleted,
        Err(_) => BranchPrune::Kept,
    }
}

/// Remove a worktree made by [`prepare`]. Errors are ignored: a leftover
/// directory is pruned on the next removal.
pub fn remove_worktree(root: &Path, worktree: &Path) {
    let path = worktree.display().to_string();
    // Twice forced: also removes a worktree left locked by an interrupted
    // `worktree add`.
    if git(root, &["worktree", "remove", "-f", "-f", &path], &[]).is_err() {
        let _ = std::fs::remove_dir_all(worktree);
        let _ = git(root, &["worktree", "prune"], &[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_entry_compares_links_and_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let p = |n: &str| dir.path().join(n);
        std::fs::write(p("a"), "same").unwrap();
        std::fs::write(p("b"), "same").unwrap();
        std::fs::write(p("c"), "diff").unwrap();
        std::fs::write(p("d"), "longer").unwrap();
        assert!(same_entry(&p("a"), &p("b")));
        assert!(!same_entry(&p("a"), &p("c")));
        assert!(!same_entry(&p("a"), &p("d")));
        assert!(!same_entry(&p("a"), &p("missing")));
        #[cfg(unix)]
        {
            std::fs::create_dir(p("dir")).unwrap();
            std::os::unix::fs::symlink("dir", p("l1")).unwrap();
            std::os::unix::fs::symlink("dir", p("l2")).unwrap();
            std::os::unix::fs::symlink("a", p("l3")).unwrap();
            assert!(same_entry(&p("l1"), &p("l2")));
            assert!(!same_entry(&p("l1"), &p("l3")));
            assert!(!same_entry(&p("l3"), &p("a")), "a link is not its target");
        }
    }

    fn run(dir: &Path, args: &[&str]) {
        git(dir, args, &SNAPSHOT_IDENTITY).unwrap();
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        run(dir.path(), &["init", "-q", "-b", "main"]);
        run(dir.path(), &["config", "core.autocrlf", "false"]);
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        run(dir.path(), &["add", "a.txt"]);
        run(dir.path(), &["commit", "-q", "-m", "first"]);
        dir
    }

    /// Past the cap, shallow matches win over many deep ones, and the
    /// ones left out are named (#314).
    #[test]
    fn worktree_include_cap_keeps_shallow_matches_and_names_the_rest() {
        let dir = repo();
        let root = dir.path();
        std::fs::write(
            root.join(".gitignore"),
            "node_modules/\nsecret.txt\ngen/\na/\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".worktreeinclude"),
            "node_modules/\nsecret.txt\ngen/*.tmp\na/b/c.log\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("node_modules/pkg/index.js"), "m\n").unwrap();
        std::fs::write(root.join("secret.txt"), "s\n").unwrap();
        // Alone in its directory, deeper than the files that fill the cap.
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/c.log"), "c\n").unwrap();
        std::fs::create_dir(root.join("gen")).unwrap();
        for i in 0..MAX_WORKTREE_INCLUDE + 5 {
            std::fs::write(root.join(format!("gen/f{i:04}.tmp")), "x\n").unwrap();
        }
        let (found, warnings) = worktree_include(root, &[]).unwrap();
        assert_eq!(found.len(), MAX_WORKTREE_INCLUDE);
        assert!(found.contains(&"node_modules".to_string()), "{found:?}");
        assert!(found.contains(&"secret.txt".to_string()), "{found:?}");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("the deepest 8 were not copied")
                && warnings[0].contains("`a/b/c.log`")
                && warnings[0].contains("7 paths in `gen/`"),
            "{warnings:?}"
        );
        // A path the call copies anyway does not take a slot.
        let (found, warnings) = worktree_include(root, &["node_modules".to_string()]).unwrap();
        assert!(!found.contains(&"node_modules".to_string()), "{found:?}");
        assert!(
            warnings[0].contains("the deepest 7 were not copied"),
            "{warnings:?}"
        );
    }

    #[test]
    fn worktree_include_keeps_whole_directories_and_single_matches() {
        let dir = repo();
        let root = dir.path();
        assert_eq!(worktree_include(root, &[]).unwrap().0, Vec::<String>::new());
        std::fs::write(root.join(".worktreeinclude"), "deps/\nsub/*.log\n").unwrap();
        std::fs::create_dir_all(root.join("deps/x")).unwrap();
        std::fs::write(root.join("deps/x/a.js"), "a").unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/run.log"), "l").unwrap();
        std::fs::write(root.join("sub/keep.txt"), "k").unwrap();
        let (mut found, warnings) = worktree_include(root, &[]).unwrap();
        found.sort();
        assert_eq!(found, ["deps", "sub/run.log"]);
        assert!(warnings.is_empty());
        // From a subdirectory, matches are relative to it.
        assert_eq!(
            worktree_include(&root.join("sub"), &[]).unwrap().0,
            ["run.log"]
        );
        // A workspace inside a whole-directory match copies none of it, and
        // says so.
        let (found, warnings) = worktree_include(&root.join("deps/x"), &[]).unwrap();
        assert!(found.is_empty());
        assert!(
            warnings[0].contains("inside the .worktreeinclude match `deps/`"),
            "{warnings:?}"
        ); // On Unix a backslash is part of a name and stays one.
        #[cfg(unix)]
        {
            std::fs::write(root.join(".worktreeinclude"), "*.env\n").unwrap();
            std::fs::write(root.join("local\\cache.env"), "x").unwrap();
            assert_eq!(worktree_include(root, &[]).unwrap().0, ["local\\cache.env"]);
            assert_eq!(
                super::git_spelling(Path::new("local\\cache.env")),
                "local\\cache.env"
            );
        }
    }

    #[test]
    fn copy_destination_must_match_existing_directory_names_exactly() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        assert!(super::safe_destination(dir.path(), Path::new("src/secret.env")).is_ok());
        assert!(super::safe_destination(dir.path(), Path::new("./src/secret.env")).is_ok());
        let found = super::safe_destination(dir.path(), Path::new("SRC/secret.env"));
        if dir.path().join("SRC").exists() {
            // A case-insensitive filesystem finds `src` for `SRC`.
            let err = found.unwrap_err();
            assert!(err.contains("differs in case"), "{err}");
        } else {
            assert!(found.is_ok());
        }
    }

    #[cfg(unix)]
    #[test]
    fn copying_never_writes_through_an_existing_entry() {
        // Two source names that differ only in case reach the same path on a
        // case-insensitive filesystem; the first may be a symlink.
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("victim"), "original\n").unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("zd")).unwrap();
        std::fs::write(src.join("b"), "OVERWRITTEN\n").unwrap();
        std::fs::write(src.join("zd/pwn"), "x\n").unwrap();
        let dst = dir.path().join("dst");
        std::fs::create_dir(&dst).unwrap();
        symlink(outside.join("victim"), dst.join("b")).unwrap();
        symlink(&outside, dst.join("zd")).unwrap();

        assert!(super::copy_new_file(&src.join("b"), &dst.join("b")).is_err());
        let mut budget = super::CopyBudget {
            files: 0,
            deadline: std::time::Instant::now() + super::COPY_MAX_TIME,
            skipped: 0,
        };
        assert!(super::copy_dir(&src.join("zd"), &dst.join("zd"), &mut budget).is_err());
        assert_eq!(
            std::fs::read_to_string(outside.join("victim")).unwrap(),
            "original\n"
        );
        assert!(!outside.join("pwn").exists());
    }

    #[cfg(unix)]
    #[test]
    fn worktree_copy_refuses_a_symlink_out_of_the_workspace() {
        let repo = repo();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), repo.path().join("link"))
            .unwrap();
        let err = check_worktree_copy(repo.path(), &["link".to_string()]).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument);
        assert!(
            err.message.contains("outside the workspace"),
            "{}",
            err.message
        );
        let (ok, missing) =
            check_worktree_copy(repo.path(), &["a.txt".to_string(), "nope".to_string()]).unwrap();
        assert_eq!(ok, vec![PathBuf::from("a.txt")]);
        assert_eq!(missing, vec!["nope".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn worktree_copy_never_writes_through_a_symlink_or_opens_a_fifo() {
        let repo = repo();
        std::fs::write(repo.path().join(".gitignore"), "cache/\nlinked\nfifo\n").unwrap();
        run(repo.path(), &["add", ".gitignore"]);
        run(repo.path(), &["commit", "-q", "-m", "ignore"]);
        let cache = repo.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("ok.txt"), "ok").unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(cache.join("pipe"))
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::create_dir_all(repo.path().join("linked")).unwrap();
        std::fs::write(repo.path().join("linked/f"), "f").unwrap();
        // Asked for by name: nothing is written, so it is not recorded as
        // copied, which would squash the result for nothing (#323).
        let status = std::process::Command::new("mkfifo")
            .arg(repo.path().join("fifo"))
            .status()
            .unwrap();
        assert!(status.success());

        let scratch = tempfile::tempdir().unwrap();
        let wt = scratch.path().join("wt");
        std::fs::create_dir_all(scratch.path().join("s")).unwrap();
        let start =
            prepare_delegate(repo.path(), None, true, &scratch.path().join("s"), &wt).unwrap();
        // A symlink already at a destination, as a tracked link at the base
        // would be.
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), wt.join("linked")).unwrap();
        let (copied, warnings) = copy_ignored(
            &start,
            repo.path(),
            &[
                PathBuf::from("cache"),
                PathBuf::from("linked"),
                PathBuf::from("fifo"),
            ],
            &[],
        );
        assert_eq!(copied, vec![PathBuf::from("cache")]);
        assert!(!wt.join("fifo").exists());
        assert_eq!(
            std::fs::read_to_string(wt.join("cache/ok.txt")).unwrap(),
            "ok"
        );
        assert!(!wt.join("cache/pipe").exists());
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
        let all = warnings.join("\n");
        assert!(all.contains("`linked`"), "{all}");
        assert!(all.contains("`fifo` was not copied"), "{all}");
        // Checked again before copying, whatever git says.
        assert!(safe_destination(&wt, Path::new("linked/x")).is_err());
        assert!(safe_destination(&wt, Path::new("linked")).is_err());
        assert!(safe_destination(&wt, Path::new("fresh/x")).is_ok());
        assert!(all.contains("skipped 1 entries"), "{all}");
        remove_worktree(repo.path(), &wt);
    }

    #[test]
    fn a_branch_from_a_removed_linked_worktree_is_pruned_from_the_git_dir() {
        let repo = repo();
        let linked = tempfile::tempdir().unwrap();
        let linked = linked.path().join("linked");
        run(
            repo.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat",
                linked.to_str().unwrap(),
            ],
        );
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(&linked, None, false, &job, &wt).unwrap();
        std::fs::write(wt.join("n.txt"), "n\n").unwrap();
        let changes =
            collect_delegate(&start, "secondo/j-linked", "m", &job.join("diff.patch")).unwrap();
        let head = changes.head.unwrap();
        // What the delegate result records as `repository`.
        let common = start.git_dir.parent().and_then(Path::parent).unwrap();
        assert_eq!(
            std::fs::canonicalize(common).unwrap(),
            std::fs::canonicalize(repo.path().join(".git")).unwrap()
        );
        remove_worktree(repo.path(), &wt);
        run(
            repo.path(),
            &["worktree", "remove", "-f", linked.to_str().unwrap()],
        );
        assert_eq!(
            prune_branch(&linked, "secondo/j-linked", &head),
            BranchPrune::Unavailable
        );
        assert_eq!(
            prune_branch(common, "secondo/j-linked", &head),
            BranchPrune::Deleted
        );
    }

    #[test]
    fn a_branch_is_pruned_only_where_secondo_left_it() {
        let repo = repo();
        let head = git(repo.path(), &["rev-parse", "HEAD"], &[]).unwrap();
        let head = head.trim();
        run(repo.path(), &["branch", "secondo/j-1"]);
        assert_eq!(
            prune_branch_if(repo.path(), "secondo/j-1", head, || false),
            BranchPrune::Kept
        );
        assert_eq!(
            prune_branch(repo.path(), "secondo/j-1", head),
            BranchPrune::Deleted
        );
        assert_eq!(
            prune_branch_if(repo.path(), "secondo/j-1", head, || false),
            BranchPrune::Missing
        );

        // Moved past secondo's commit: kept.
        run(repo.path(), &["branch", "secondo/j-2"]);
        let other = repo.path().join("b.txt");
        std::fs::write(&other, "two\n").unwrap();
        run(repo.path(), &["checkout", "-q", "secondo/j-2"]);
        run(repo.path(), &["add", "b.txt"]);
        run(repo.path(), &["commit", "-q", "-m", "mine"]);
        run(repo.path(), &["checkout", "-q", "main"]);
        assert_eq!(
            prune_branch(repo.path(), "secondo/j-2", head),
            BranchPrune::Kept
        );

        // Checked out in a worktree: kept.
        run(repo.path(), &["branch", "secondo/j-3"]);
        let wt = tempfile::tempdir().unwrap();
        let wt_path = wt.path().join("wt");
        run(
            repo.path(),
            &[
                "worktree",
                "add",
                "-q",
                wt_path.to_str().unwrap(),
                "secondo/j-3",
            ],
        );
        assert_eq!(
            prune_branch(repo.path(), "secondo/j-3", head),
            BranchPrune::Kept
        );

        // Being rebased, so HEAD is detached: kept.
        run(repo.path(), &["branch", "secondo/j-4"]);
        run(repo.path(), &["checkout", "-q", "--detach"]);
        let rebase = repo.path().join(".git").join("rebase-merge");
        std::fs::create_dir_all(&rebase).unwrap();
        std::fs::write(rebase.join("head-name"), "refs/heads/secondo/j-4\n").unwrap();
        assert_eq!(
            prune_branch(repo.path(), "secondo/j-4", head),
            BranchPrune::Kept
        );
        std::fs::remove_dir_all(&rebase).unwrap();
        assert_eq!(
            prune_branch(repo.path(), "secondo/j-4", head),
            BranchPrune::Deleted
        );

        assert_eq!(
            prune_branch(&repo.path().join("gone"), "secondo/j-1", head),
            BranchPrune::Unavailable
        );
    }

    /// A result's ref is created only: a ref that exists is not moved,
    /// and a symbolic ref is not written through (#583).
    #[test]
    fn create_ref_never_moves_or_follows_a_ref() {
        let repo = repo();
        let root = repo.path();
        let first = git_line(root, &["rev-parse", "HEAD"], &[]).unwrap();
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        run(root, &["add", "b.txt"]);
        run(root, &["commit", "-q", "-m", "second"]);
        let second = git_line(root, &["rev-parse", "HEAD"], &[]).unwrap();

        create_ref(root, "refs/secondo/jobs/j/a", &first).unwrap();
        assert!(create_ref(root, "refs/secondo/jobs/j/a", &second).is_err());
        assert_eq!(
            ref_commit(root, "refs/secondo/jobs/j/a"),
            Some(first.clone())
        );

        // A symbolic ref of the name, to a branch and to nothing.
        run(
            root,
            &["symbolic-ref", "refs/secondo/jobs/j/s", "refs/heads/main"],
        );
        assert!(create_ref(root, "refs/secondo/jobs/j/s", &first).is_err());
        assert_eq!(ref_commit(root, "refs/heads/main"), Some(second));
        run(
            root,
            &["symbolic-ref", "refs/secondo/jobs/j/d", "refs/heads/absent"],
        );
        let _ = create_ref(root, "refs/secondo/jobs/j/d", &first);
        assert_eq!(ref_commit(root, "refs/heads/absent"), None);
        assert_eq!(ref_commit(root, "refs/secondo/jobs/missing"), None);
    }

    #[test]
    fn a_failed_worktree_add_is_worktree_failed() {
        let repo = repo();
        let target = tempfile::tempdir().unwrap();
        // git refuses a worktree at a directory that already has files.
        let worktree = target.path().join("wt");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join("busy.txt"), "x").unwrap();
        let err = add_worktree(repo.path(), &worktree, "HEAD").unwrap_err();
        assert_eq!(err.code, ErrorCode::WorktreeFailed, "{err:?}");
        assert!(
            err.message.contains("git worktree add failed"),
            "{}",
            err.message
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn delegate_collects_a_case_rename_with_a_precomposed_index() {
        let repo = repo();
        let root = repo.path();
        let (_state, job, wt) = scratch();
        let from = "cafe\u{301}.txt";
        let to = "CAFE\u{301}.txt";
        std::fs::write(root.join(from), "same\n").unwrap();
        if !root.join(to).exists() {
            return;
        }
        run(root, &["config", "core.ignoreCase", "true"]);
        run(root, &["config", "core.precomposeUnicode", "true"]);
        run(root, &["add", "-A"]);
        run(root, &["commit", "-qm", "store the precomposed name"]);
        let start = prepare_delegate(root, None, false, &job, &wt).unwrap();
        std::fs::rename(wt.join(from), wt.join("temporary-name")).unwrap();
        std::fs::rename(wt.join("temporary-name"), wt.join(to)).unwrap();
        let branch = "secondo/j-unicode-case";
        let changes = collect_delegate(&start, branch, "rename", &job.join("diff.patch")).unwrap();
        assert_eq!(changes.changed_files, ["CAFÉ.txt", "café.txt"]);
        assert_eq!(
            git(root, &["ls-tree", "-rz", "--name-only", branch], &[]).unwrap(),
            "CAFÉ.txt\0a.txt\0",
        );
        remove_worktree(root, &wt);
    }

    #[test]
    fn delegate_collects_case_only_file_and_directory_renames() {
        let repo = repo();
        let root = repo.path();
        let (_state, job, wt) = scratch();

        // Exercise the aliasing behavior only where both names address the
        // same entry. On a case-sensitive volume it is an ordinary rename.
        std::fs::create_dir_all(&job).unwrap();
        std::fs::write(job.join("case-probe"), "").unwrap();
        if !job.join("CASE-PROBE").is_file() {
            return;
        }

        std::fs::write(
            root.join(".gitignore"),
            "src/private.txt\nSRC/PRIVATE.txt\n",
        )
        .unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("sample.txt"), "same\n").unwrap();
        std::fs::write(root.join("src/private.txt"), "tracked despite ignore\n").unwrap();
        std::fs::write(root.join("src/keep.txt"), "keep\n").unwrap();
        run(root, &["config", "core.ignoreCase", "true"]);
        run(root, &["add", ".gitignore", "sample.txt", "src/keep.txt"]);
        run(root, &["add", "-f", "src/private.txt"]);
        run(root, &["commit", "-qm", "record original spellings"]);
        std::fs::write(root.join("a.txt"), "caller's local edit\n").unwrap();
        run(root, &["add", "a.txt"]);
        let caller_index = std::fs::read(root.join(".git/index")).unwrap();

        let start = prepare_delegate(root, None, false, &job, &wt).unwrap();
        for (from, to) in [
            ("sample.txt", "SAMPLE.txt"),
            ("src", "SRC"),
            ("SRC/private.txt", "SRC/PRIVATE.txt"),
        ] {
            std::fs::rename(wt.join(from), wt.join("temporary-name")).unwrap();
            std::fs::rename(wt.join("temporary-name"), wt.join(to)).unwrap();
        }
        std::fs::write(wt.join("SRC/keep.txt"), "also changed\n").unwrap();
        let branch = "secondo/j-case";
        let changes = collect_delegate(&start, branch, "rename", &job.join("diff.patch")).unwrap();
        assert_eq!(changes.branch.as_deref(), Some(branch));
        assert_eq!(
            changes.changed_files,
            [
                "SAMPLE.txt",
                "SRC/PRIVATE.txt",
                "SRC/keep.txt",
                "sample.txt",
                "src/keep.txt",
                "src/private.txt"
            ],
        );
        assert_eq!(
            git_line(root, &["ls-tree", "-r", "--name-only", branch], &[]).unwrap(),
            ".gitignore\nSAMPLE.txt\nSRC/PRIVATE.txt\nSRC/keep.txt\na.txt",
        );
        assert_eq!(
            git_line(root, &["show", "secondo/j-case:SRC/keep.txt"], &[]).unwrap(),
            "also changed",
        );
        assert_eq!(
            std::fs::read(root.join(".git/index")).unwrap(),
            caller_index
        );
        let names: Vec<_> = std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(names.contains(&"sample.txt".into()) && names.contains(&"src".into()));
        remove_worktree(root, &wt);
    }

    #[cfg(unix)]
    #[test]
    fn delegate_runs_none_of_the_repositorys_hooks() {
        use std::os::unix::fs::PermissionsExt;
        let repo = repo();
        let hooks = repo.path().join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let log = repo.path().join("hooks.log");
        for name in [
            "post-checkout",
            "post-commit",
            "pre-commit",
            "reference-transaction",
        ] {
            let hook = hooks.join(name);
            std::fs::write(
                &hook,
                format!("#!/bin/sh\necho {name} >> '{}'\n", log.display()),
            )
            .unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        run(
            repo.path(),
            &["config", "core.hooksPath", &hooks.to_string_lossy()],
        );
        std::fs::write(repo.path().join("a.txt"), "one\ntwo\n").unwrap();

        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, true, &job, &wt).unwrap();
        std::fs::write(wt.join("b.txt"), "b\n").unwrap();
        collect_delegate(&start, "secondo/j-hooks", "m", &job.join("diff.patch")).unwrap();
        assert!(!log.exists(), "{}", std::fs::read_to_string(&log).unwrap());

        // The hooks do run for the caller's own commands.
        let status = Command::new("git")
            .args(["branch", "probe"])
            .current_dir(repo.path())
            .status()
            .unwrap();
        assert!(status.success() && log.exists());
    }

    #[cfg(unix)]
    #[test]
    fn collect_ignores_a_rewritten_worktree_gitlink() {
        let repo = repo();
        let (s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, true, &job, &wt).unwrap();
        // The backend points the worktree at a repository it controls,
        // whose config runs a command on `git add`.
        let evil = s.path().join("evil");
        run(s.path(), &["init", "-q", &evil.to_string_lossy()]);
        let marker = s.path().join("ran");
        std::fs::write(
            evil.join(".git").join("config"),
            format!(
                "[filter \"f\"]\n\tclean = sh -c 'touch {}; cat'\n[core]\n\tfsmonitor = sh -c 'touch {}'\n",
                marker.display(),
                marker.display()
            ),
        )
        .unwrap();
        std::fs::write(wt.join(".gitattributes"), "* filter=f\n").unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", evil.join(".git").display()),
        )
        .unwrap();
        std::fs::write(wt.join("b.txt"), "b\n").unwrap();

        let changes =
            collect_delegate(&start, "secondo/j-link", "m", &job.join("diff.patch")).unwrap();
        assert!(!marker.exists(), "a command from the rewritten gitdir ran");
        assert!(
            changes.changed_files.contains(&"b.txt".to_string()),
            "{changes:?}"
        );
        // The branch is in the caller's repository.
        run(repo.path(), &["rev-parse", "--verify", "secondo/j-link"]);
    }

    #[cfg(unix)]
    #[test]
    fn collect_removes_a_planted_submodule_repository() {
        let repo = repo();
        // The base has a submodule entry; the worktree gets an empty dir.
        let head = git_line(repo.path(), &["rev-parse", "HEAD"], &[]).unwrap();
        run(
            repo.path(),
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},sub"),
            ],
        );
        run(repo.path(), &["commit", "-q", "-m", "sub"]);
        let (s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();

        // The backend makes `sub` a repository whose config runs a command
        // when git refreshes its index.
        let marker = s.path().join("ran");
        let sub = wt.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        run(&sub, &["init", "-q"]);
        std::fs::write(sub.join("f"), "f\n").unwrap();
        std::fs::write(sub.join(".gitattributes"), "f filter=x\n").unwrap();
        run(&sub, &["add", "f", ".gitattributes"]);
        std::fs::write(
            sub.join(".git").join("config"),
            format!(
                "[filter \"x\"]\n\tclean = sh -c 'touch {}; cat'\n",
                marker.display()
            ),
        )
        .unwrap();
        // Make the index entry stale so status rereads the file.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(sub.join("f"), "f\n").unwrap();
        std::fs::write(wt.join("b.txt"), "b\n").unwrap();

        let changes =
            collect_delegate(&start, "secondo/j-sub", "m", &job.join("diff.patch")).unwrap();
        assert!(!marker.exists(), "a command from the planted submodule ran");
        assert_eq!(changes.removed_git_entries, vec!["sub/.git"]);
        assert!(!sub.join(".git").exists());
    }

    /// A stand-in for git that exits at once, leaving a child holding its
    /// output open: the deadline still ends the call (#350).
    #[cfg(unix)]
    #[test]
    fn a_child_holding_gits_output_open_is_stopped_at_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!("sleep 30 & echo $! > '{}'", pidfile.display()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let started = std::time::Instant::now();
        let err = run_git(cmd, Duration::from_millis(300)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5), "{err}");
        assert!(err.contains("output was still open"), "{err}");
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !crate::host::running(pid as u32),
            "the child is still running"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_git_command_that_runs_too_long_is_stopped() {
        // A stand-in for git that starts a child, in its own group as
        // git_command does.
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!(
                "sleep 30 & echo $! > '{}'; wait",
                pidfile.display()
            ))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let started = std::time::Instant::now();
        let err = run_git(cmd, Duration::from_millis(300)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10), "{err}");
        assert!(err.contains("did not finish within"), "{err}");
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let alive = crate::host::running(pid as u32);
        assert!(!alive, "the child git started is still running");
    }

    #[test]
    fn git_commands_drop_inherited_repository_variables() {
        let cmd = git_command(Path::new("."));
        let removed: Vec<String> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_CONFIG_PARAMETERS",
        ] {
            assert!(removed.iter().any(|r| r == name), "{name}: {removed:?}");
        }
        assert!(
            !removed.iter().any(|r| r == "GIT_CONFIG_GLOBAL"),
            "{removed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn collect_removes_new_symlinks_that_point_outside() {
        use std::os::unix::fs::symlink;
        let repo = repo();
        // The base tracks an outside link and an inside one.
        symlink("/usr", repo.path().join("kept")).unwrap();
        symlink("a.txt", repo.path().join("tracked")).unwrap();
        run(repo.path(), &["add", "kept", "tracked"]);
        run(repo.path(), &["commit", "-q", "-m", "links"]);
        // An ignored link in the caller's tree that the run never sees.
        std::fs::write(repo.path().join(".git/info/exclude"), ".venv\n").unwrap();
        symlink("/usr", repo.path().join(".venv")).unwrap();
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        std::fs::create_dir_all(wt.join("venv")).unwrap();
        std::fs::write(wt.join(".gitignore"), "venv/\n").unwrap();
        std::fs::write(wt.join("foo"), "decoy\n").unwrap();
        std::fs::remove_file(wt.join("tracked")).unwrap();
        for (target, link) in [
            ("/etc", "abs"),
            ("../../outside", "rel"),
            ("../../x", "sub/up"),
            (".git/config", "gitlink"),
            ("../.GIT", "sub/gitcase"),
            (".", "p"),
            ("p/p/p/../../..", "chain"),
            ("P/..", "case_chain"),
            ("d\\e/..", "backslash"),
            ("kept/bin", "through_kept"),
            ("KEPT/bin", "through_kept_case"),
            ("kept", "to_kept"),
            (".venv/bin", "through_caller"),
            ("/etc", ":(icase)FOO"),
            ("/etc", "tracked"),
            ("a.txt", "inside"),
            ("../a.txt", "sub/parent"),
            ("/usr", "venv/python"),
        ] {
            symlink(target, wt.join(link)).unwrap();
        }
        // A link the run made hard to delete is still left out.
        std::fs::create_dir_all(wt.join("locked")).unwrap();
        symlink("/etc", wt.join("locked").join("evil")).unwrap();
        let perms = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
        std::fs::set_permissions(wt.join("locked"), perms(0o555)).unwrap();

        let changes =
            collect_delegate(&start, "secondo/j-links", "m", &job.join("diff.patch")).unwrap();
        std::fs::set_permissions(wt.join("locked"), perms(0o755)).unwrap();
        assert_eq!(
            changes.removed_symlinks,
            vec![
                ":(icase)FOO",
                "abs",
                "backslash",
                "case_chain",
                "chain",
                "gitlink",
                "locked/evil",
                "rel",
                "sub/gitcase",
                "sub/up",
                "through_caller",
                "through_kept",
                "through_kept_case",
                "to_kept",
                "tracked",
            ]
        );
        // The decoy and the tracked link's base version are kept.
        assert_eq!(
            changes.changed_files,
            vec![".gitignore", "foo", "inside", "p", "sub/parent"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn collect_removes_new_links_that_redirect_existing_ones() {
        use std::os::unix::fs::symlink;
        let repo = repo();
        // The base tracks a/b/f and d -> a/b/../.., which resolves to the root.
        std::fs::create_dir_all(repo.path().join("a/b")).unwrap();
        std::fs::write(repo.path().join("a/b/f"), "f\n").unwrap();
        symlink("a/b/../..", repo.path().join("d")).unwrap();
        run(repo.path(), &["add", "a", "d"]);
        run(repo.path(), &["commit", "-q", "-m", "base"]);
        // Only the caller's tree has x/y and an ignored link through it.
        std::fs::write(repo.path().join(".git/info/exclude"), "cache\nx/y/\n").unwrap();
        std::fs::create_dir_all(repo.path().join("x/y")).unwrap();
        symlink("x/y/../..", repo.path().join("cache")).unwrap();
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        std::fs::remove_dir_all(wt.join("a/b")).unwrap();
        symlink(".", wt.join("a/b")).unwrap();
        std::fs::create_dir_all(wt.join("x")).unwrap();
        symlink("..", wt.join("x/y")).unwrap();
        symlink("a", wt.join("ok")).unwrap();

        let changes =
            collect_delegate(&start, "secondo/j-redir", "m", &job.join("diff.patch")).unwrap();
        assert_eq!(changes.removed_symlinks, vec!["a/b", "x/y"]);
        assert_eq!(changes.changed_files, vec!["a/b/f", "ok"]);
    }

    #[cfg(unix)]
    #[test]
    fn collect_removes_new_links_that_redirect_absolute_links_under_any_spelling() {
        use std::os::unix::fs::symlink;
        let repo = repo();
        let outside = tempfile::tempdir().unwrap();
        let alias = outside.path().join("alias");
        symlink(repo.path(), &alias).unwrap();
        let name = repo.path().file_name().unwrap().to_str().unwrap();
        // Each base link names the repository another way and dangles until
        // `n` exists; with `n -> sub` it would point above the root.
        std::fs::create_dir(repo.path().join("sub")).unwrap();
        std::fs::write(repo.path().join("sub/s"), "s\n").unwrap();
        for (link, target) in [
            ("d1", format!("{}/n/../..", repo.path().display())),
            ("d2", format!("{}/../{name}/n/../..", repo.path().display())),
            ("d3", format!("{}/n/../..", alias.display())),
            ("d4", format!("../{name}/n/../..")),
        ] {
            symlink(target, repo.path().join(link)).unwrap();
        }
        run(repo.path(), &["add", "-A"]);
        run(repo.path(), &["commit", "-q", "-m", "base"]);
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        symlink("sub", wt.join("n")).unwrap();
        std::fs::write(wt.join("a.txt"), "a\n").unwrap();

        let changes =
            collect_delegate(&start, "secondo/j-spell", "m", &job.join("diff.patch")).unwrap();
        assert_eq!(changes.removed_symlinks, vec!["n"]);
        assert_eq!(changes.changed_files, vec!["a.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_looping_base_link_does_not_leave_out_every_new_link() {
        use std::os::unix::fs::symlink;
        let repo = repo();
        std::fs::write(repo.path().join("a.txt"), "a\n").unwrap();
        symlink("loop", repo.path().join("loop")).unwrap();
        symlink("y", repo.path().join("x")).unwrap();
        symlink("x", repo.path().join("y")).unwrap();
        run(repo.path(), &["add", "-A"]);
        run(repo.path(), &["commit", "-q", "-m", "base"]);
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        symlink("a.txt", wt.join("ok")).unwrap();
        let changes =
            collect_delegate(&start, "secondo/j-loop", "m", &job.join("diff.patch")).unwrap();
        assert!(changes.removed_symlinks.is_empty(), "{changes:?}");
        assert!(changes.unresolved_links.is_empty(), "{changes:?}");
        assert_eq!(changes.changed_files, vec!["ok"]);

        // A loop outside the repository ends the same way.
        let repo = super::tests::repo();
        let outside = tempfile::tempdir().unwrap();
        let (o1, o2) = (outside.path().join("oloop1"), outside.path().join("oloop2"));
        symlink(&o2, &o1).unwrap();
        symlink(&o1, &o2).unwrap();
        symlink(o1.join("x"), repo.path().join("d")).unwrap();
        run(repo.path(), &["add", "-A"]);
        run(repo.path(), &["commit", "-q", "-m", "base"]);
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        symlink("a.txt", wt.join("ok")).unwrap();
        let changes =
            collect_delegate(&start, "secondo/j-oloop", "m", &job.join("diff.patch")).unwrap();
        assert!(changes.removed_symlinks.is_empty(), "{changes:?}");
        assert!(changes.unresolved_links.is_empty(), "{changes:?}");
        assert_eq!(changes.changed_files, vec!["ok"]);

        // One that grows without repeating cannot be followed: every new
        // link is left out, and the base link is named.
        let repo = super::tests::repo();
        std::fs::write(repo.path().join("a.txt"), "a\n").unwrap();
        symlink("grow/a", repo.path().join("grow")).unwrap();
        run(repo.path(), &["add", "-A"]);
        run(repo.path(), &["commit", "-q", "-m", "base"]);
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        symlink("a.txt", wt.join("ok")).unwrap();
        let changes =
            collect_delegate(&start, "secondo/j-grow", "m", &job.join("diff.patch")).unwrap();
        assert_eq!(changes.removed_symlinks, vec!["ok"]);
        assert_eq!(changes.unresolved_links, vec!["grow"]);
    }

    #[cfg(unix)]
    #[test]
    fn collect_removes_new_links_that_redirect_through_a_chain() {
        use std::os::unix::fs::symlink;
        let repo = repo();
        // f -> x, e -> f, d -> e/..: d is the root. g2 dangles; h -> g2, k -> h/..
        std::fs::create_dir_all(repo.path().join("x")).unwrap();
        std::fs::write(repo.path().join("x/1"), "1\n").unwrap();
        for (target, link) in [
            ("x", "f"),
            ("f", "e"),
            ("e/..", "d"),
            ("g2", "h"),
            ("h/..", "k"),
            ("/usr", "kept"),
            ("Y/kept/bin", "docs"),
        ] {
            symlink(target, repo.path().join(link)).unwrap();
        }
        run(repo.path(), &["add", "-A"]);
        run(repo.path(), &["commit", "-q", "-m", "chains"]);
        // The caller's ignored link climbs through the tracked e.
        std::fs::write(repo.path().join(".git/info/exclude"), "cache\n").unwrap();
        symlink("e/..", repo.path().join("cache")).unwrap();
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        // Retarget the tracked f, make the dangling g2 a link, and give
        // docs -> Y/kept/bin (no ..) a Y that leads to kept -> /usr.
        std::fs::remove_file(wt.join("f")).unwrap();
        symlink(".", wt.join("f")).unwrap();
        symlink(".", wt.join("g2")).unwrap();
        symlink(".", wt.join("Y")).unwrap();

        let changes =
            collect_delegate(&start, "secondo/j-chain", "m", &job.join("diff.patch")).unwrap();
        assert_eq!(changes.removed_symlinks, vec!["Y", "f", "g2"]);
        assert!(
            changes.changed_files.is_empty(),
            "{:?}",
            changes.changed_files
        );
    }

    #[test]
    fn redirectable_paths_are_the_ones_resolving_a_link_visits() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap().join("repo");
        std::fs::create_dir(&root).unwrap();
        let r =
            |link, target: &str, links| super::redirectable(link, target, links, &root).unwrap();
        let none = std::collections::HashMap::new();
        assert_eq!(r("d", "a/b/../..", &none), vec!["a", "a/b"]);
        assert_eq!(r("s/d", "A/../c", &none), vec!["s/a", "s/c"]);
        assert_eq!(
            r("d", "X/kept/bin", &none),
            vec!["x", "x/kept", "x/kept/bin"]
        );
        assert!(r("d", "../a", &none).is_empty());
        // Through a chain e -> g, d -> e/..: both e and g matter.
        let links = std::collections::HashMap::from([
            ("e".to_string(), vec!["g".to_string()]),
            ("loop".to_string(), vec!["loop".to_string()]),
            ("x".to_string(), vec!["y".to_string()]),
            ("y".to_string(), vec!["x".to_string()]),
            ("grow".to_string(), vec!["grow/a".to_string()]),
            ("c".to_string(), vec!["p".to_string(), "q".to_string()]),
        ]);
        assert_eq!(r("d", "e/..", &links), vec!["e", "g"]);
        // A loop ends its own walk.
        assert_eq!(r("d", "loop/..", &links), vec!["loop"]);
        let mut cycle = r("d", "x/..", &links);
        cycle.sort();
        assert_eq!(cycle, vec!["x", "y"]);
        // A walk that grows without repeating is reported, not cut short.
        assert!(super::redirectable("d", "grow/..", &links, &root).is_none());
        // Under any spelling the filesystem resolves to the root: an
        // absolute path, a `..` detour, a symlinked directory outside, `..`
        // back in from above.
        #[cfg(unix)]
        {
            let root_s = root.display().to_string();
            assert_eq!(
                r("s/d", &format!("{root_s}/Y/kept"), &none),
                vec!["y", "y/kept"]
            );
            assert_eq!(
                r("d", &format!("{root_s}/../repo/n/../.."), &none),
                vec!["n"]
            );
            let alias = dir.path().join("alias");
            std::os::unix::fs::symlink(&root, &alias).unwrap();
            assert_eq!(
                r("d", &format!("{}/n/../..", alias.display()), &none),
                vec!["n"]
            );
        }
        assert_eq!(r("d", "../repo/n/../..", &none), vec!["n"]);
        // A link whose target depends on the process following it fails
        // closed.
        #[cfg(target_os = "linux")]
        assert!(super::redirectable("d", "/proc/self/cwd/n/../..", &none, &root).is_none());
        // A path that leaves and never returns visits nothing more.
        assert!(r("d", "../elsewhere/x", &none).is_empty());
        assert!(
            r("d", "/usr/bin", &none)
                .iter()
                .all(|p| !p.starts_with('y'))
        );
        // Both of two links that differ only in case are followed.
        let mut both = r("d", "c", &links);
        both.sort();
        assert_eq!(both, vec!["c", "p", "q"]);
    }

    #[cfg(unix)]
    #[test]
    fn collect_restores_a_base_link_turned_into_a_directory() {
        use std::os::unix::fs::symlink;
        let repo = repo();
        std::fs::create_dir_all(repo.path().join("a/b")).unwrap();
        std::fs::write(repo.path().join("a/b/f"), "f\n").unwrap();
        symlink("a/b", repo.path().join("e")).unwrap();
        symlink("e/../..", repo.path().join("d")).unwrap();
        run(repo.path(), &["add", "-A"]);
        run(repo.path(), &["commit", "-q", "-m", "base"]);
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        std::fs::remove_file(wt.join("e")).unwrap();
        std::fs::create_dir_all(wt.join("e")).unwrap();
        std::fs::write(wt.join("e/file"), "x\n").unwrap();
        symlink(".", wt.join("e/x")).unwrap();
        // A path that differs only in case goes too: a case-insensitive
        // checkout would make it the same directory.
        std::fs::write(wt.join("e/upper"), "u\n").unwrap();
        let blob = git(&wt, &["hash-object", "-w", "e/upper"], &[]).unwrap();
        let entry = format!("100644,{},E/upper", blob.trim());
        run(&wt, &["update-index", "--add", "--cacheinfo", &entry]);
        std::fs::write(wt.join("kept.txt"), "k\n").unwrap();

        let changes =
            collect_delegate(&start, "secondo/j-dir", "m", &job.join("diff.patch")).unwrap();
        // On a case-sensitive filesystem `add -A` drops E/upper itself.
        assert!(changes.removed_symlinks.contains(&"e".to_string()));
        assert_eq!(changes.changed_files, vec!["kept.txt"]);
        let tree = git(
            repo.path(),
            &["ls-tree", "-r", "--name-only", "secondo/j-dir"],
            &[],
        )
        .unwrap();
        assert!(
            !tree.lines().any(|l| l.to_lowercase().starts_with("e/")),
            "{tree}"
        );
    }

    #[test]
    fn link_targets_are_refused_by_a_strict_rule() {
        for target in [
            "..\0",
            ".git\0/hooks",
            ".git::$INDEX_ALLOCATION/config",
            "C:/x",
            "a\tb",
            "caf\u{e9}",
            "a\\b",
            "a/../b",
            "/etc",
            "../x",
        ] {
            assert!(link_path("l", target).is_none(), "{target:?}");
        }
        assert_eq!(
            link_path("sub/l", "../a/b"),
            Some(vec!["a".into(), "a/b".into()])
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_the_runs_own_commits_is_not_kept_in_history() {
        use std::os::unix::fs::symlink;
        let repo = repo();
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        // The backend commits an outside link, then commits its removal.
        symlink("/etc", wt.join("evil")).unwrap();
        let commit = |msg: &str| {
            run(&wt, &["add", "-A"]);
            run(
                &wt,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-q",
                    "-m",
                    msg,
                ],
            );
        };
        commit("add link");
        std::fs::remove_file(wt.join("evil")).unwrap();
        std::fs::write(wt.join("b.txt"), "b\n").unwrap();
        commit("remove link");

        let changes =
            collect_delegate(&start, "secondo/j-hist", "m", &job.join("diff.patch")).unwrap();
        assert!(changes.squashed);
        let log = git(
            repo.path(),
            &[
                "log",
                "--raw",
                "--format=%s",
                &format!("{}..secondo/j-hist", start.base),
            ],
            &[],
        )
        .unwrap();
        assert!(!log.contains("evil"), "{log}");
        assert_eq!(changes.changed_files, vec!["b.txt"]);
    }

    #[test]
    fn a_copied_path_in_the_runs_own_commits_is_not_kept_in_history() {
        let repo = repo();
        std::fs::write(repo.path().join(".gitignore"), ".env\n").unwrap();
        run(repo.path(), &["add", ".gitignore"]);
        run(repo.path(), &["commit", "-q", "-m", "ignore"]);
        std::fs::write(repo.path().join(".env"), "SECRET=1\n").unwrap();
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        let (copied, _) = copy_ignored(&start, repo.path(), &[PathBuf::from(".env")], &[]);
        assert_eq!(copied, vec![PathBuf::from(".env")]);
        let start = DelegateStart { copied, ..start };
        // A backend that can commit adds the copy with its change.
        std::fs::write(wt.join("b.txt"), "b\n").unwrap();
        run(&wt, &["add", "-f", ".env", "b.txt"]);
        run(
            &wt,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "task",
            ],
        );

        let changes =
            collect_delegate(&start, "secondo/j-copy", "m", &job.join("diff.patch")).unwrap();
        assert!(changes.squashed);
        let log = git(
            repo.path(),
            &[
                "log",
                "--name-only",
                "--format=%s",
                &format!("{}..secondo/j-copy", start.base),
            ],
            &[],
        )
        .unwrap();
        assert!(!log.contains(".env"), "{log}");
        assert_eq!(changes.changed_files, vec!["b.txt"]);
        remove_worktree(repo.path(), &wt);
    }

    #[test]
    fn a_merge_left_pending_with_a_copied_path_is_not_kept_in_history() {
        let repo = repo();
        std::fs::write(repo.path().join(".gitignore"), ".env\n").unwrap();
        run(repo.path(), &["add", ".gitignore"]);
        run(repo.path(), &["commit", "-q", "-m", "ignore"]);
        std::fs::write(repo.path().join(".env"), "SECRET=1\n").unwrap();
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        let (copied, _) = copy_ignored(&start, repo.path(), &[PathBuf::from(".env")], &[]);
        let start = DelegateStart { copied, ..start };
        // The backend commits the copy on a side branch, then leaves a
        // merge of it pending with another change staged.
        let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
        run(&wt, &["checkout", "-q", "-b", "side"]);
        run(&wt, &["add", "-f", ".env"]);
        run(&wt, &[&id[..], &["commit", "-q", "-m", "side"]].concat());
        run(&wt, &["checkout", "-q", "--detach", &start.base]);
        run(
            &wt,
            &[&id[..], &["merge", "-q", "--no-ff", "--no-commit", "side"]].concat(),
        );
        std::fs::write(wt.join("b.txt"), "b\n").unwrap();

        let changes =
            collect_delegate(&start, "secondo/j-merge", "m", &job.join("diff.patch")).unwrap();
        assert!(changes.squashed);
        let log = git(
            repo.path(),
            &[
                "log",
                "--name-only",
                "--format=%s",
                &format!("{}..secondo/j-merge", start.base),
            ],
            &[],
        )
        .unwrap();
        assert!(!log.contains(".env"), "{log}");
        let parents = git(
            repo.path(),
            &["rev-list", "--parents", "-1", "secondo/j-merge"],
            &[],
        )
        .unwrap();
        assert_eq!(
            parents.split_whitespace().count(),
            2,
            "one parent: {parents}"
        );
        remove_worktree(repo.path(), &wt);
    }

    /// A source swapped for a link outside the repository after the
    /// call's check is not copied (#300).
    #[cfg(unix)]
    #[test]
    fn a_source_swapped_for_an_outside_link_is_not_copied() {
        let repo = repo();
        std::fs::write(repo.path().join(".gitignore"), "cache\n").unwrap();
        run(repo.path(), &["add", ".gitignore"]);
        run(repo.path(), &["commit", "-q", "-m", "ignore"]);
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("id_rsa"), "private\n").unwrap();
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        // Checked as a directory inside; now a link to outside.
        std::os::unix::fs::symlink(outside.path(), repo.path().join("cache")).unwrap();
        let (copied, warnings) = copy_ignored(&start, repo.path(), &[PathBuf::from("cache")], &[]);
        assert!(copied.is_empty(), "{copied:?}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("resolves outside the workspace")),
            "{warnings:?}"
        );
        assert!(!wt.join("cache").exists());
        remove_worktree(repo.path(), &wt);
    }

    /// A copy named in another Unicode form, as git reports it with
    /// precomposeUnicode, is still a copy where the filesystem treats both
    /// spellings as one (#323).
    #[test]
    #[cfg(unix)]
    fn a_copy_named_in_another_unicode_form_stays_out() {
        let repo = repo();
        std::fs::write(repo.path().join(".gitignore"), "caf*\n.cfg\nbld/\n").unwrap();
        std::fs::create_dir_all(repo.path().join("src/local")).unwrap();
        std::fs::write(repo.path().join("src/local/x"), "x\n").unwrap();
        run(repo.path(), &["add", ".gitignore", "src"]);
        run(repo.path(), &["commit", "-q", "-m", "ignore"]);
        std::fs::write(repo.path().join(".cfg"), "c\n").unwrap();
        std::fs::create_dir_all(repo.path().join("bld/local")).unwrap();
        std::fs::write(repo.path().join("bld/local/y"), "y\n").unwrap();
        let decomposed = "cafe\u{301}";
        std::fs::create_dir(repo.path().join(decomposed)).unwrap();
        std::fs::write(repo.path().join(decomposed).join("k"), "short\n").unwrap();
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        let config =
            |k: &str| git(&wt, &["config", "--bool", k], &[]).is_ok_and(|v| v.trim() == "true");
        // Only where the volume folds names and git precomposes them.
        let one_name = std::fs::symlink_metadata(wt.join("caf\u{e9}")).is_err()
            && std::fs::create_dir(wt.join("probe-\u{e9}")).is_ok()
            && std::fs::symlink_metadata(wt.join("probe-e\u{301}")).is_ok();
        if !(config("core.ignoreCase") && config("core.precomposeUnicode") && one_name) {
            remove_worktree(repo.path(), &wt);
            return;
        }
        std::fs::remove_dir(wt.join("probe-\u{e9}")).unwrap();
        let (copied, _) = copy_ignored(
            &start,
            repo.path(),
            &[
                PathBuf::from(decomposed),
                PathBuf::from(".cfg"),
                PathBuf::from("bld/local"),
            ],
            &[],
        );
        assert_eq!(copied.len(), 3);
        let fp = copy_fingerprints(&start, &copied);
        let start = DelegateStart {
            copied,
            copied_blobs: fp.blobs,
            copied_links: fp.links,
            copied_lf_digests: fp.lf_digests,
            ..start
        };
        // The run unignores it and renames it in another case.
        std::fs::write(wt.join(".gitignore"), "").unwrap();
        std::fs::rename(wt.join(decomposed), wt.join("CAF\u{c9}")).unwrap();
        // A tracked edit hard-linked at a copy's path, and a copy's parent
        // turned into a link to tracked edits, are not copies.
        std::fs::write(wt.join("a.txt"), "edited\n").unwrap();
        std::fs::remove_file(wt.join(".cfg")).unwrap();
        std::fs::hard_link(wt.join("a.txt"), wt.join(".cfg")).unwrap();
        std::fs::write(wt.join("src/local/x"), "edited\n").unwrap();
        std::fs::remove_dir_all(wt.join("bld")).unwrap();
        std::os::unix::fs::symlink("src", wt.join("bld")).unwrap();
        std::fs::write(wt.join("b.txt"), "b\n").unwrap();
        let changes =
            collect_delegate(&start, "secondo/j-nfc", "m", &job.join("diff.patch")).unwrap();
        let mut files = changes.changed_files.clone();
        files.sort();
        assert_eq!(
            files,
            vec![".gitignore", "a.txt", "b.txt", "src/local/x"],
            "{changes:?}"
        );
        remove_worktree(repo.path(), &wt);
    }

    /// A copied symlink moved out of its ignored directory stays out of
    /// the result, matched by its target (#323).
    #[cfg(unix)]
    #[test]
    fn a_moved_copied_symlink_stays_out_of_the_result() {
        let repo = repo();
        std::fs::write(repo.path().join(".gitignore"), "cache/\n").unwrap();
        run(repo.path(), &["add", ".gitignore"]);
        run(repo.path(), &["commit", "-q", "-m", "ignore"]);
        std::fs::create_dir(repo.path().join("cache")).unwrap();
        std::os::unix::fs::symlink(
            "some/relative/target-path.txt",
            repo.path().join("cache/link"),
        )
        .unwrap();
        std::os::unix::fs::symlink("a.txt", repo.path().join("cache/short")).unwrap();
        std::fs::write(repo.path().join("cache/secret"), "secret-token-value-123").unwrap();
        std::os::unix::fs::symlink(
            "kept/relative/target-path.txt",
            repo.path().join("cache/kept"),
        )
        .unwrap();
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        let (copied, _) = copy_ignored(&start, repo.path(), &[PathBuf::from("cache")], &[]);
        let fp = copy_fingerprints(&start, &copied);
        assert!(fp.warnings.is_empty(), "{:?}", fp.warnings);
        assert_eq!(fp.links.len(), 3, "{fp:?}");
        let start = DelegateStart {
            copied,
            copied_blobs: fp.blobs,
            copied_links: fp.links,
            ..start
        };
        // Moved; a short target too. The run's own link with a copied
        // link's target, while that copy stays, is its own, as is a file
        // holding a target's text.
        std::fs::rename(wt.join("cache/link"), wt.join("moved-link")).unwrap();
        std::fs::rename(wt.join("cache/short"), wt.join("moved-short")).unwrap();
        std::os::unix::fs::symlink("kept/relative/target-path.txt", wt.join("own-link")).unwrap();
        std::fs::write(wt.join("text.txt"), "some/relative/target-path.txt").unwrap();
        // A link whose target is a copied file's content is that content.
        std::os::unix::fs::symlink("secret-token-value-123", wt.join("secret-link")).unwrap();
        std::fs::write(wt.join("b.txt"), "b\n").unwrap();
        let changes =
            collect_delegate(&start, "secondo/j-link", "m", &job.join("diff.patch")).unwrap();
        let mut elsewhere = changes.left_out_copies_elsewhere.clone();
        elsewhere.sort();
        assert_eq!(elsewhere, vec!["moved-link", "moved-short", "secret-link"]);
        assert_eq!(changes.changed_files, vec!["b.txt", "own-link", "text.txt"]);
        remove_worktree(repo.path(), &wt);
    }

    /// A copied directory moved away, with a symlink to it left in its
    /// place, does not make its links look as copied (#323).
    #[cfg(unix)]
    #[test]
    fn a_copied_directory_moved_behind_a_link_stays_out() {
        let repo = repo();
        std::fs::write(repo.path().join(".gitignore"), "cache\n").unwrap();
        run(repo.path(), &["add", ".gitignore"]);
        run(repo.path(), &["commit", "-q", "-m", "ignore"]);
        std::fs::create_dir(repo.path().join("cache")).unwrap();
        std::os::unix::fs::symlink("x", repo.path().join("cache/link")).unwrap();
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        let (copied, _) = copy_ignored(&start, repo.path(), &[PathBuf::from("cache")], &[]);
        let fp = copy_fingerprints(&start, &copied);
        // Kept without the target, which can be sensitive.
        let plan = serde_json::to_string(&fp.links).unwrap();
        assert!(!plan.contains("\"x\""), "{plan}");
        let start = DelegateStart {
            copied,
            copied_links: fp.links,
            ..start
        };
        std::fs::rename(wt.join("cache"), wt.join("published")).unwrap();
        std::os::unix::fs::symlink("published", wt.join("cache")).unwrap();
        let changes =
            collect_delegate(&start, "secondo/j-dirlink", "m", &job.join("diff.patch")).unwrap();
        assert!(
            changes
                .left_out_copies_elsewhere
                .contains(&"published/link".to_string()),
            "{changes:?}"
        );
        remove_worktree(repo.path(), &wt);
    }

    /// Any path bytes pass to `hash-object --stdin-paths` (#323).
    #[cfg(unix)]
    #[test]
    fn files_with_any_name_bytes_are_hashed_in_one_call() {
        use std::os::unix::ffi::OsStrExt;
        let repo = repo();
        let odd = repo
            .path()
            .join(std::ffi::OsStr::from_bytes(b"odd\xff \"name\"\n.txt"));
        if std::fs::write(&odd, "content of the odd one\n").is_err() {
            return; // A filesystem that refuses non-UTF-8 names.
        }
        let plain = repo.path().join("plain.txt");
        std::fs::write(&plain, "plain content here\n").unwrap();
        let raw = |args: &[&str], input: Option<&[u8]>| git_raw(repo.path(), args, &[], input);
        let ids: Vec<String> = hash_files(&[&odd, &plain], &raw)
            .into_iter()
            .flatten()
            .collect();
        let want = |text: &str| {
            String::from_utf8_lossy(
                &git_raw(
                    repo.path(),
                    &["hash-object", "--stdin"],
                    &[],
                    Some(text.as_bytes()),
                )
                .unwrap(),
            )
            .trim()
            .to_string()
        };
        assert_eq!(
            ids,
            vec![
                want("content of the odd one\n"),
                want("plain content here\n")
            ]
        );
    }

    /// The copy's content is recognized by the fingerprint taken when it
    /// was copied, after the caller changed the original (#323).
    #[test]
    fn a_moved_copy_stays_out_after_the_caller_changes_the_original() {
        let repo = repo();
        std::fs::write(repo.path().join(".gitignore"), ".env\n.crlf\n.c16\n.cid\n").unwrap();
        run(repo.path(), &["add", ".gitignore"]);
        run(repo.path(), &["commit", "-q", "-m", "ignore"]);
        std::fs::write(repo.path().join(".env"), "SECRET=hunter2-original\n").unwrap();
        // CRLF, which staging with autocrlf turns into another blob.
        std::fs::write(repo.path().join(".crlf"), "TOKEN=crlf-original-1\r\n").unwrap();
        // 16 bytes, so 15 in LF form: under the size cutoff for matching.
        std::fs::write(repo.path().join(".c16"), "SECRET=1234567\r\n").unwrap();
        std::fs::write(
            repo.path().join(".cid"),
            "KEY=ident-secret $Id: 0123abcd $\r\n",
        )
        .unwrap();
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        let (copied, _) = copy_ignored(
            &start,
            repo.path(),
            &[
                PathBuf::from(".env"),
                PathBuf::from(".crlf"),
                PathBuf::from(".c16"),
                PathBuf::from(".cid"),
            ],
            &[],
        );
        let fp = copy_fingerprints(&start, &copied);
        assert!(fp.warnings.is_empty(), "{:?}", fp.warnings);
        assert_eq!(fp.blobs.len(), 4, "{fp:?}");
        // The CRLF files' LF forms too.
        assert_eq!(fp.lf_digests.len(), 3, "{fp:?}");
        let copied_blobs = fp.blobs;
        let copied_lf_digests = fp.lf_digests;
        let start = DelegateStart {
            copied,
            copied_blobs,
            copied_lf_digests,
            ..start
        };
        // The run moves the copy; the caller edits the original meanwhile.
        run(&wt, &["config", "core.autocrlf", "true"]);
        std::fs::rename(wt.join(".env"), wt.join("leak.txt")).unwrap();
        // Kept as CRLF on disk, staged as LF; and written out as LF, as
        // git can check it out, so both forms are LF.
        std::fs::copy(wt.join(".crlf"), wt.join("crlf-leak.txt")).unwrap();
        std::fs::write(wt.join("lf-leak.txt"), "TOKEN=crlf-original-1\n").unwrap();
        std::fs::remove_file(wt.join(".crlf")).unwrap();
        std::fs::write(wt.join("short-lf.txt"), "SECRET=1234567\n").unwrap();
        std::fs::remove_file(wt.join(".c16")).unwrap();
        std::fs::remove_file(repo.path().join(".c16")).unwrap();
        // Saved as LF where `ident` collapses `$Id$` at staging.
        std::fs::write(wt.join(".gitattributes"), "*.id ident\n").unwrap();
        std::fs::write(wt.join("x.id"), "KEY=ident-secret $Id: 0123abcd $\n").unwrap();
        std::fs::remove_file(wt.join(".cid")).unwrap();
        std::fs::remove_file(repo.path().join(".cid")).unwrap();
        std::fs::write(repo.path().join(".env"), "SECRET=rotated-since\n").unwrap();
        std::fs::remove_file(repo.path().join(".crlf")).unwrap();
        std::fs::write(wt.join("b.txt"), "b\n").unwrap();
        let changes =
            collect_delegate(&start, "secondo/j-fp", "m", &job.join("diff.patch")).unwrap();
        let mut elsewhere = changes.left_out_copies_elsewhere.clone();
        elsewhere.sort();
        assert_eq!(
            elsewhere,
            vec![
                "crlf-leak.txt",
                "leak.txt",
                "lf-leak.txt",
                "short-lf.txt",
                "x.id"
            ]
        );
        assert_eq!(changes.changed_files, vec![".gitattributes", "b.txt"]);
        remove_worktree(repo.path(), &wt);
    }

    #[test]
    fn a_copy_moved_or_renamed_in_case_stays_out_of_the_result() {
        let repo = repo();
        std::fs::write(repo.path().join(".gitignore"), ".env\ncache/\n").unwrap();
        std::fs::create_dir(repo.path().join("settings")).unwrap();
        std::fs::write(repo.path().join("settings/old.toml"), "old\n").unwrap();
        run(repo.path(), &["add", ".gitignore", "settings"]);
        run(repo.path(), &["commit", "-q", "-m", "ignore"]);
        // CRLF, which staging with autocrlf turns into another blob.
        std::fs::write(repo.path().join(".env"), "SECRET=1\r\n").unwrap();
        std::fs::create_dir_all(repo.path().join("cache")).unwrap();
        std::fs::write(repo.path().join("cache/data"), "cached\n").unwrap();
        std::fs::write(repo.path().join("cache/flag"), "true\n").unwrap();
        std::fs::write(repo.path().join("cache/lf.conf"), "KEY=2 # a setting\n").unwrap();
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, false, &job, &wt).unwrap();
        let (copied, _) = copy_ignored(
            &start,
            repo.path(),
            &[PathBuf::from(".env"), PathBuf::from("cache")],
            &[],
        );
        assert_eq!(copied.len(), 2, "{copied:?}");
        let start = DelegateStart { copied, ..start };
        // The run moves the copy to a new name, staged with line endings
        // converted, copies it over a tracked directory it deleted, and
        // makes its own change.
        run(&wt, &["config", "core.autocrlf", "true"]);
        std::fs::copy(wt.join(".env"), wt.join("local-settings")).unwrap();
        std::fs::remove_dir_all(wt.join("settings")).unwrap();
        std::fs::rename(wt.join(".env"), wt.join("settings")).unwrap();
        std::fs::write(wt.join("b.txt"), "b\n").unwrap();
        // An LF copy saved with CRLF, which staging turns back into the
        // copy's own blob.
        std::fs::write(wt.join("lf-copy.conf"), "KEY=2 # a setting\r\n").unwrap();
        // New work that only shares a short copy's bytes, while that copy
        // stays where it was, is the run's own (#329).
        std::fs::write(wt.join("other.txt"), "true\n").unwrap();
        // A short copy moved away with a link left in its place is moved.
        #[cfg(unix)]
        {
            std::fs::rename(wt.join("cache/data"), wt.join("data-moved")).unwrap();
            std::os::unix::fs::symlink("../data-moved", wt.join("cache/data")).unwrap();
        }
        // Where git ignores case, a file the run puts in a copied
        // directory spelled in another case is the copy's too. Only a
        // volume that keeps case apart can hold both spellings here.
        run(&wt, &["config", "core.ignoreCase", "true"]);
        let case_sensitive = !wt.join("CACHE").exists();
        if case_sensitive {
            std::fs::create_dir(wt.join("CACHE")).unwrap();
            std::fs::write(wt.join("CACHE/new.txt"), "made by the run\n").unwrap();
            // `cache/` ignores it too where case is ignored.
            run(&wt, &["add", "-f", "CACHE/new.txt"]);
        }

        let changes =
            collect_delegate(&start, "secondo/j-moved", "m", &job.join("diff.patch")).unwrap();
        let mut elsewhere = changes.left_out_copies_elsewhere.clone();
        elsewhere.sort();
        let mut want = vec!["lf-copy.conf", "local-settings", "settings"];
        if cfg!(unix) {
            want.insert(0, "data-moved");
        }
        if case_sensitive {
            want.insert(0, "CACHE/new.txt");
        }
        assert_eq!(elsewhere, want);
        // The deletion under `settings` is the run's own and stays.
        assert_eq!(
            changes.changed_files,
            vec!["b.txt", "other.txt", "settings/old.toml"]
        );
        let patch = std::fs::read_to_string(job.join("diff.patch")).unwrap();
        assert!(!patch.contains("SECRET"), "{patch}");
        remove_worktree(repo.path(), &wt);
    }

    #[test]
    fn protected_git_paths_cover_the_whole_common_dir() {
        let repo = repo();
        assert!(
            protected_git_paths(repo.path()).is_empty(),
            "not a linked worktree"
        );
        let (_s, job, wt) = scratch();
        prepare_delegate(repo.path(), None, true, &job, &wt).unwrap();
        let paths = protected_git_paths(&wt);
        let common = std::fs::canonicalize(repo.path().join(".git")).unwrap();
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert_eq!(std::fs::canonicalize(&paths[0]).unwrap(), common);
    }

    #[test]
    fn delegate_starts_from_uncommitted_work_and_leaves_the_caller_alone() {
        let repo = repo();
        let (_s, job, wt) = scratch();
        std::fs::write(repo.path().join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(repo.path().join("new.txt"), "untracked\n").unwrap();
        let status_before = git(repo.path(), &["status", "--porcelain"], &[]).unwrap();
        let start = prepare_delegate(repo.path(), None, true, &job, &wt).unwrap();
        assert!(start.includes_uncommitted);
        assert_eq!(
            std::fs::read_to_string(wt.join("new.txt")).unwrap(),
            "untracked\n"
        );

        // The backend edits one file and adds another.
        std::fs::write(wt.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(wt.join("b.txt"), "b\n").unwrap();
        let diff = job.join("diff.patch");
        let changes =
            collect_delegate(&start, "secondo/j-test", "secondo delegate j-test", &diff).unwrap();
        assert_eq!(changes.branch.as_deref(), Some("secondo/j-test"));
        assert_eq!(changes.changed_files, vec!["a.txt", "b.txt"]);
        let patch = std::fs::read_to_string(&diff).unwrap();
        assert!(
            patch.contains("+three") && !patch.contains("+two"),
            "{patch}"
        );
        assert!(
            !patch.contains("untracked"),
            "the caller's own changes are not in it"
        );

        // The caller's tree, index and branch are untouched.
        assert_eq!(
            git(repo.path(), &["status", "--porcelain"], &[]).unwrap(),
            status_before
        );
        assert_eq!(
            git_line(repo.path(), &["branch", "--show-current"], &[]).unwrap(),
            "main"
        );
        remove_worktree(&start.repo_root, &wt);
        assert!(git(repo.path(), &["rev-parse", "secondo/j-test"], &[]).is_ok());
    }

    #[test]
    fn a_delegate_that_changes_nothing_makes_no_branch() {
        let repo = repo();
        let (_s, job, wt) = scratch();
        let start = prepare_delegate(repo.path(), None, true, &job, &wt).unwrap();
        assert!(!start.includes_uncommitted);
        let changes =
            collect_delegate(&start, "secondo/j-none", "m", &job.join("diff.patch")).unwrap();
        assert_eq!(changes, DelegateChanges::default());
        assert!(
            git(
                repo.path(),
                &["rev-parse", "--verify", "secondo/j-none"],
                &[]
            )
            .is_err()
        );
        remove_worktree(&start.repo_root, &wt);
    }

    fn scratch() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let job = dir.path().join("job");
        std::fs::create_dir_all(&job).unwrap();
        let wt = dir.path().join("worktrees").join("j-1");
        (dir, job, wt)
    }

    #[test]
    fn a_copied_index_keeps_the_original_modification_time() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("index");
        std::fs::write(&from, "index").unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(&from)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let to = dir.path().join("copy");
        super::copy_index(&from, &to).unwrap();
        assert_eq!(std::fs::metadata(&to).unwrap().modified().unwrap(), old);
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "index");
    }

    #[test]
    fn working_tree_includes_untracked_and_leaves_the_index_alone() {
        let repo = repo();
        std::fs::write(repo.path().join("a.txt"), "two\n").unwrap();
        std::fs::write(repo.path().join("new.txt"), "fresh\n").unwrap();
        let status_before = git(repo.path(), &["status", "--porcelain"], &[]).unwrap();
        let (_s, job, wt) = scratch();

        let p = prepare(
            repo.path(),
            &Target::WorkingTree,
            &job,
            &wt,
            DEFAULT_MAX_DIFF_BYTES,
        )
        .unwrap();
        assert_eq!(p.coverage.files_reviewed, vec!["a.txt", "new.txt"]);
        let diff = std::fs::read_to_string(&p.diff_path).unwrap();
        assert!(diff.contains("+fresh"));
        assert!(diff.contains("+two"));
        assert_eq!(
            std::fs::read_to_string(wt.join("new.txt")).unwrap(),
            "fresh\n"
        );

        // The caller's index and tree are as they were.
        assert_eq!(
            git(repo.path(), &["status", "--porcelain"], &[]).unwrap(),
            status_before
        );
        remove_worktree(&p.repo_root, &wt);
        assert!(!wt.exists());
        assert_eq!(
            git(repo.path(), &["worktree", "list"], &[])
                .unwrap()
                .lines()
                .count(),
            1
        );
    }

    #[test]
    fn staged_leaves_out_unstaged_changes() {
        let repo = repo();
        std::fs::write(repo.path().join("staged.txt"), "s\n").unwrap();
        run(repo.path(), &["add", "staged.txt"]);
        std::fs::write(repo.path().join("a.txt"), "unstaged\n").unwrap();
        let (_s, job, wt) = scratch();
        let p = prepare(
            repo.path(),
            &Target::Staged,
            &job,
            &wt,
            DEFAULT_MAX_DIFF_BYTES,
        )
        .unwrap();
        assert_eq!(p.coverage.files_reviewed, vec!["staged.txt"]);
        remove_worktree(&p.repo_root, &wt);
    }

    #[test]
    fn branch_uses_the_merge_base_and_names_a_missing_base() {
        let repo = repo();
        run(repo.path(), &["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo.path().join("b.txt"), "b\n").unwrap();
        run(repo.path(), &["add", "b.txt"]);
        run(repo.path(), &["commit", "-q", "-m", "b"]);
        let (_s, job, wt) = scratch();
        let p = prepare(
            repo.path(),
            &Target::Branch {
                base: "main".into(),
            },
            &job,
            &wt,
            DEFAULT_MAX_DIFF_BYTES,
        )
        .unwrap();
        assert_eq!(p.coverage.files_reviewed, vec!["b.txt"]);
        remove_worktree(&p.repo_root, &wt);

        let (_s, job, wt) = scratch();
        let e = prepare(
            repo.path(),
            &Target::Branch {
                base: "nope".into(),
            },
            &job,
            &wt,
            DEFAULT_MAX_DIFF_BYTES,
        )
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArgument);
        assert!(e.message.contains("`nope`"));
    }

    #[test]
    fn root_commit_diffs_against_the_empty_tree() {
        let repo = repo();
        let (_s, job, wt) = scratch();
        let p = prepare(
            repo.path(),
            &Target::Commit { rev: "HEAD".into() },
            &job,
            &wt,
            DEFAULT_MAX_DIFF_BYTES,
        )
        .unwrap();
        assert_eq!(p.coverage.files_reviewed, vec!["a.txt"]);
        remove_worktree(&p.repo_root, &wt);
    }

    #[test]
    fn empty_working_tree_is_nothing_to_review() {
        let repo = repo();
        let (_s, job, wt) = scratch();
        let e = prepare(
            repo.path(),
            &Target::WorkingTree,
            &job,
            &wt,
            DEFAULT_MAX_DIFF_BYTES,
        )
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::NothingToReview);
        assert!(!wt.exists());
    }

    #[test]
    fn outside_a_repository_is_not_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        let (_s, job, wt) = scratch();
        let e = prepare(
            dir.path(),
            &Target::WorkingTree,
            &job,
            &wt,
            DEFAULT_MAX_DIFF_BYTES,
        )
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::NotARepository);
    }

    #[test]
    fn binary_files_are_skipped_and_large_diffs_cut() {
        let repo = repo();
        std::fs::write(repo.path().join("blob.bin"), [0u8, 159, 146, 150, 0, 1]).unwrap();
        std::fs::write(repo.path().join("big.txt"), "x\n".repeat(5000)).unwrap();
        let (_s, job, wt) = scratch();
        let p = prepare(repo.path(), &Target::WorkingTree, &job, &wt, 1000).unwrap();
        assert_eq!(p.coverage.files_reviewed, vec!["big.txt"]);
        assert_eq!(
            p.coverage.files_skipped,
            vec![SkippedFile {
                path: "blob.bin".into(),
                reason: "binary".into()
            }]
        );
        assert!(p.coverage.truncated);
        assert!(p.coverage.diff_bytes > 1000);
        assert_eq!(std::fs::metadata(&p.diff_path).unwrap().len(), 1000);
        remove_worktree(&p.repo_root, &wt);
    }

    #[test]
    fn files_after_the_cut_are_skipped_as_size_limit() {
        let repo = repo();
        std::fs::write(repo.path().join("a-big.txt"), "x\n".repeat(5000)).unwrap();
        std::fs::create_dir(repo.path().join("gen")).unwrap();
        for i in 0..3 {
            std::fs::write(repo.path().join(format!("gen/{i}.txt")), "y\n").unwrap();
        }
        let (_s, job, wt) = scratch();
        let p = prepare(repo.path(), &Target::WorkingTree, &job, &wt, 1000).unwrap();
        assert!(p.coverage.truncated);
        assert_eq!(p.coverage.files_reviewed, vec!["a-big.txt"]);
        let skipped: Vec<_> = p
            .coverage
            .files_skipped
            .iter()
            .map(|s| (s.path.as_str(), s.reason.as_str()))
            .collect();
        assert_eq!(
            skipped,
            vec![
                ("gen/0.txt", "size_limit"),
                ("gen/1.txt", "size_limit"),
                ("gen/2.txt", "size_limit")
            ]
        );
        remove_worktree(&p.repo_root, &wt);

        // A cut that keeps every header leaves every file reviewed.
        let (_s, job, wt) = scratch();
        let p = prepare(repo.path(), &Target::WorkingTree, &job, &wt, 1 << 20).unwrap();
        assert!(!p.coverage.truncated);
        assert_eq!(p.coverage.files_reviewed.len(), 4);
        remove_worktree(&p.repo_root, &wt);
    }

    /// A file turned into a symlink is written with two headers; the count
    /// must not run one file ahead after it.
    #[cfg(unix)]
    #[test]
    fn a_type_change_before_the_cut_counts_two_headers() {
        let repo = repo();
        // a.txt (committed) becomes a symlink and sorts first.
        std::fs::remove_file(repo.path().join("a.txt")).unwrap();
        std::os::unix::fs::symlink("elsewhere", repo.path().join("a.txt")).unwrap();
        std::fs::write(repo.path().join("b-big.txt"), "x\n".repeat(5000)).unwrap();
        std::fs::write(repo.path().join("c.txt"), "y\n").unwrap();
        let (_s, job, wt) = scratch();
        let p = prepare(repo.path(), &Target::WorkingTree, &job, &wt, 1000).unwrap();
        assert!(p.coverage.truncated);
        assert_eq!(p.coverage.files_reviewed, vec!["b-big.txt"]);
        let skipped: Vec<_> = p
            .coverage
            .files_skipped
            .iter()
            .map(|s| (s.path.as_str(), s.reason.as_str()))
            .collect();
        assert_eq!(skipped, vec![("a.txt", "symlink"), ("c.txt", "size_limit")]);
        assert_eq!(p.coverage.readable_files(), vec!["b-big.txt", "c.txt"]);
        remove_worktree(&p.repo_root, &wt);
    }

    #[test]
    fn diff_headers_counts_file_headers() {
        assert_eq!(diff_headers(b""), 0);
        assert_eq!(
            diff_headers(b"diff --git a/x b/x\n+1\ndiff --git a/y b/y\n"),
            2
        );
        assert_eq!(
            diff_headers(b"diff --git a/x b/x\n+diff --git in a line\ndiff --g"),
            1
        );
    }

    #[test]
    fn symlinks_and_submodules_are_skipped() {
        let raw = ":000000 120000 0000000 1111111 A\0link\0:000000 160000 0000000 2222222 A\0vendor/sub\0:100644 100644 3333333 4444444 M\0src/main.rs\0:120000 000000 5555555 0000000 D\0old-link\0";
        let c = coverage_from(raw, "", None);
        assert_eq!(c.files_reviewed, vec!["src/main.rs"]);
        let skipped: Vec<_> = c
            .files_skipped
            .iter()
            .map(|s| (s.path.as_str(), s.reason.as_str()))
            .collect();
        assert_eq!(
            skipped,
            vec![
                ("link", "symlink"),
                ("vendor/sub", "submodule"),
                ("old-link", "symlink")
            ]
        );
    }
}
