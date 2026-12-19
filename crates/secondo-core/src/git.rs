//! Git targets for review and challenge: a snapshot commit, a detached
//! worktree of it, and the diff as a file.
//!
//! Nothing here changes the caller's working tree, index or refs. The
//! snapshot of uncommitted work is a commit built from a copy of the index,
//! and the worktree's metadata under `.git/worktrees` is the only thing
//! added to the repository; it is removed with the worktree.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::envelope::{ErrorCode, ErrorInfo, NextStep};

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

/// What a review read and what it skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Coverage {
    /// Files whose changes are in the diff.
    pub files_reviewed: Vec<String>,
    /// Changed files left out, with the reason.
    pub files_skipped: Vec<SkippedFile>,
    /// Whether the diff was cut at `max_diff_bytes`.
    pub truncated: bool,
    /// Size of the full diff in bytes.
    pub diff_bytes: u64,
}

/// A changed file that was not reviewed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SkippedFile {
    /// Path relative to the repository root.
    pub path: String,
    /// `binary`, `symlink` or `submodule`.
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
fn git(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .envs(envs.iter().copied())
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not run git: {e}"))?;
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

fn internal(message: String) -> ErrorInfo {
    ErrorInfo::new(ErrorCode::Internal, message)
}

/// The repository root of `workspace`.
pub fn repo_root(workspace: &Path) -> Result<PathBuf, ErrorInfo> {
    git_line(workspace, &["rev-parse", "--show-toplevel"], &[])
        .map(PathBuf::from)
        .map_err(|_| {
            ErrorInfo::new(
                ErrorCode::NotARepository,
                format!("{} is not inside a git repository", workspace.display()),
            )
            .next_step(NextStep::tool(
                "secondo_challenge",
                serde_json::json!({"subject": {"paths": ["<files to read>"]}}),
            ))
        })
}

fn resolve_commit(root: &Path, rev: &str) -> Option<String> {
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

fn empty_tree(root: &Path) -> Result<String, String> {
    // `git mktree` with empty input prints the empty tree for the
    // repository's hash algorithm, SHA-1 or SHA-256.
    let output = Command::new("git")
        .arg("mktree")
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("could not run git: {e}"))?;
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
    let index = PathBuf::from(git_line(root, &["rev-parse", "--git-path", "index"], &[])?);
    let index = if index.is_absolute() {
        index
    } else {
        root.join(index)
    };
    let tmp_index = scratch.join("snapshot.index");
    if index.is_file() {
        std::fs::copy(&index, &tmp_index).map_err(|e| format!("could not copy the index: {e}"))?;
    }
    let tmp = tmp_index.display().to_string();
    let env = [("GIT_INDEX_FILE", tmp.as_str())];
    if all {
        git(root, &["add", "-A"], &env)?;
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

    let coverage = coverage(&root, &from, &snapshot)?;
    if coverage.files_reviewed.is_empty() && coverage.files_skipped.is_empty() {
        return Err(ErrorInfo::new(
            ErrorCode::NothingToReview,
            target.nothing_message(),
        ));
    }

    let diff_path = scratch.join("diff.patch");
    let diff_bytes = write_diff(&root, &from, &snapshot, &diff_path)?;
    let truncated = diff_bytes > max_diff_bytes;
    if truncated {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&diff_path)
            .map_err(|e| internal(format!("could not open the diff: {e}")))?;
        file.set_len(max_diff_bytes)
            .map_err(|e| internal(format!("could not cut the diff: {e}")))?;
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

/// Stream the diff straight into a file, never through a pipe buffer.
fn write_diff(root: &Path, from: &str, to: &str, path: &Path) -> Result<u64, ErrorInfo> {
    let file =
        File::create(path).map_err(|e| internal(format!("could not create the diff file: {e}")))?;
    let status = Command::new("git")
        .args([
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-renames",
            "--no-textconv",
            from,
            to,
        ])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::null())
        .status()
        .map_err(|e| internal(format!("could not run git diff: {e}")))?;
    if !status.success() {
        return Err(internal("git diff failed".to_string()));
    }
    std::fs::metadata(path)
        .map(|m| m.len())
        .map_err(|e| internal(format!("could not read the diff file: {e}")))
}

/// Which changed files the diff covers, and which are skipped.
fn coverage(root: &Path, from: &str, to: &str) -> Result<Coverage, ErrorInfo> {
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
    Ok(coverage_from(&raw, &numstat))
}

pub(crate) fn coverage_from(raw: &str, numstat: &str) -> Coverage {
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
    while let Some(meta) = fields.next() {
        if meta.is_empty() {
            continue;
        }
        let Some(path) = fields.next() else { break };
        // ":<old mode> <new mode> <old sha> <new sha> <status>"
        let mut parts = meta.trim_start_matches(':').split(' ');
        let old_mode = parts.next().unwrap_or_default();
        let new_mode = parts.next().unwrap_or_default();
        let is = |mode: &str| new_mode == mode || (new_mode == "000000" && old_mode == mode);
        let reason = if is("160000") {
            Some("submodule")
        } else if is("120000") {
            Some("symlink")
        } else if binary.contains(path) {
            Some("binary")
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
    git(
        root,
        &["worktree", "add", "--detach", "--quiet", &path, commit],
        &[],
    )
    .map(|_| ())
    .map_err(|e| {
        ErrorInfo::new(
            ErrorCode::WorktreeFailed,
            format!("git worktree add failed: {e}"),
        )
    })
}

/// Remove a worktree made by [`prepare`]. Errors are ignored: a leftover
/// directory is pruned on the next removal.
pub fn remove_worktree(root: &Path, worktree: &Path) {
    let path = worktree.display().to_string();
    if git(root, &["worktree", "remove", "--force", &path], &[]).is_err() {
        let _ = std::fs::remove_dir_all(worktree);
        let _ = git(root, &["worktree", "prune"], &[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn scratch() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let job = dir.path().join("job");
        std::fs::create_dir_all(&job).unwrap();
        let wt = dir.path().join("worktrees").join("j-1");
        (dir, job, wt)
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
    fn symlinks_and_submodules_are_skipped() {
        let raw = ":000000 120000 0000000 1111111 A\0link\0:000000 160000 0000000 2222222 A\0vendor/sub\0:100644 100644 3333333 4444444 M\0src/main.rs\0:120000 000000 5555555 0000000 D\0old-link\0";
        let c = coverage_from(raw, "");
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
