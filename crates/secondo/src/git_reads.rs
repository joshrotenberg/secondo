//! `secondo git-reads --root <dir>`: a small MCP server that a Claude Code
//! review runs (issue 153). Its tools read the history of the review's
//! snapshot with `git log`, `git show`, `git blame` and `git diff`, so the
//! reviewer can check the code's history without a shell.
//!
//! The tools take typed fields, never raw git arguments: secondo builds
//! each command from a fixed option list, puts revisions before a `--` it
//! adds itself, and refuses a revision that starts with `-` and a path that
//! is absolute or leaves the repository. Every read is of committed
//! objects (`blame` and `diff` name revisions, never the working tree), so
//! no clean filter runs. Git runs without a shell through
//! [`git::git_command`] (no hooks, fsmonitor or optional locks), with
//! external diff and text conversion helpers, signature checks, the pager
//! and lazy fetches off, and stops with its whole process group after
//! [`TIME_LIMIT`].

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use schemars::JsonSchema;
use secondo_core::git;
use serde::Deserialize;
use tower_mcp::{CallToolResult, McpRouter, StdioTransport, ToolBuilder};

/// The most output returned from one command.
const MAX_OUTPUT: usize = 256 * 1024;

/// How long one command may run, output included.
const TIME_LIMIT: Duration = Duration::from_secs(30);

/// `log` lists at most this many commits.
const MAX_COUNT: u32 = 500;

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LogArgs {
    /// A revision or range, such as `HEAD~10..HEAD`; default `HEAD`.
    pub rev: Option<String>,
    /// Only commits that touch these paths, relative to the repository root.
    #[serde(default)]
    pub paths: Vec<String>,
    /// At most this many commits; default 50, at most 500.
    pub max_count: Option<u32>,
    /// One line per commit (short hash and subject).
    #[serde(default)]
    pub oneline: bool,
    /// Include each commit's patch.
    #[serde(default)]
    pub patch: bool,
    /// Include each commit's changed-file summary.
    #[serde(default)]
    pub stat: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowArgs {
    /// A commit, or `<rev>:<path>` for a file at a revision.
    pub rev: String,
    /// Limit a commit's patch to these paths.
    #[serde(default)]
    pub paths: Vec<String>,
    /// The changed-file summary instead of the patch.
    #[serde(default)]
    pub stat: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlameArgs {
    /// The file, relative to the repository root.
    pub path: String,
    /// The revision to blame; default `HEAD`, the snapshot under review.
    pub rev: Option<String>,
    /// First line (1-based); with `end_line`, blame only that range.
    pub start_line: Option<u32>,
    /// Last line.
    pub end_line: Option<u32>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiffArgs {
    /// The older revision.
    pub from: String,
    /// The newer revision; default `HEAD`, the snapshot under review.
    pub to: Option<String>,
    /// Only these paths.
    #[serde(default)]
    pub paths: Vec<String>,
    /// The changed-file summary instead of the patch.
    #[serde(default)]
    pub stat: bool,
}

/// A revision as given, or why it is refused.
fn rev(value: &str) -> Result<String, String> {
    if value.is_empty() || value.starts_with('-') || value.contains('\0') {
        return Err(format!("`{value}` is not a revision"));
    }
    Ok(value.to_string())
}

/// A path inside the repository, or why it is refused.
fn path(value: &str) -> Result<String, String> {
    let p = Path::new(value);
    let inside = !value.is_empty()
        && !value.contains('\0')
        && !value.starts_with(':')
        && p.components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if inside {
        Ok(value.to_string())
    } else {
        Err(format!(
            "`{value}` is refused: give a path relative to the repository root"
        ))
    }
}

fn paths(values: &[String]) -> Result<Vec<String>, String> {
    values.iter().map(|v| path(v)).collect()
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|s| (*s).to_string()).collect()
}

/// Options every log and show gets: no helpers, no signature checks, no
/// color.
const NO_HELPERS: [&str; 4] = [
    "--no-ext-diff",
    "--no-textconv",
    "--no-show-signature",
    "--no-color",
];

pub fn log_args(a: &LogArgs) -> Result<Vec<String>, String> {
    let count = a.max_count.unwrap_or(50).clamp(1, MAX_COUNT);
    let mut out = strings(&["log"]);
    out.extend(strings(&NO_HELPERS));
    out.push(format!("--max-count={count}"));
    // Fixed formats, with no signature placeholders.
    let format = if a.oneline {
        "--format=%h %s"
    } else {
        "--format=medium"
    };
    out.push(format.to_string());
    if a.patch {
        out.push("--patch".into());
    }
    if a.stat {
        out.push("--stat".into());
    }
    out.push(rev(a.rev.as_deref().unwrap_or("HEAD"))?);
    out.push("--".into());
    out.extend(paths(&a.paths)?);
    Ok(out)
}

pub fn show_args(a: &ShowArgs) -> Result<Vec<String>, String> {
    let mut out = strings(&["show"]);
    out.extend(strings(&NO_HELPERS));
    out.push("--format=medium".into());
    if a.stat {
        out.push("--stat".into());
    }
    out.push(rev(&a.rev)?);
    out.push("--".into());
    out.extend(paths(&a.paths)?);
    Ok(out)
}

pub fn blame_args(a: &BlameArgs) -> Result<Vec<String>, String> {
    let mut out = strings(&["blame", "--no-textconv"]);
    match (a.start_line, a.end_line) {
        (Some(s), Some(e)) if s >= 1 && e >= s => out.push(format!("-L{s},{e}")),
        (Some(s), None) if s >= 1 => out.push(format!("-L{s},")),
        (None, None) => {}
        _ => return Err("`start_line` and `end_line` must be 1 or more, in order".into()),
    }
    out.push(rev(a.rev.as_deref().unwrap_or("HEAD"))?);
    out.push("--".into());
    out.push(path(&a.path)?);
    Ok(out)
}

pub fn diff_args(a: &DiffArgs) -> Result<Vec<String>, String> {
    let mut out = strings(&["diff", "--no-ext-diff", "--no-textconv", "--no-color"]);
    if a.stat {
        out.push("--stat".into());
    }
    out.push(rev(&a.from)?);
    out.push(rev(a.to.as_deref().unwrap_or("HEAD"))?);
    out.push("--".into());
    out.extend(paths(&a.paths)?);
    Ok(out)
}

/// Run git with `args` in `root` and return its output, or why it failed.
async fn run_git(root: PathBuf, args: Result<Vec<String>, String>) -> CallToolResult {
    let args = match args {
        Ok(a) => a,
        Err(e) => return CallToolResult::error(e),
    };
    let command = args[0].clone();
    let output = tokio::task::spawn_blocking(move || {
        let mut cmd = git::git_command(&root);
        cmd.args([
            "--no-pager",
            "-c",
            "diff.external=",
            "-c",
            "log.showSignature=false",
        ])
        .args(&args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env("GIT_NO_LAZY_FETCH", "1")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_PAGER");
        git::run_git(cmd, TIME_LIMIT)
    })
    .await;
    let output = match output {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return CallToolResult::error(e),
        Err(e) => return CallToolResult::error(format!("could not run git: {e}")),
    };
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return CallToolResult::error(format!("`git {command}` failed: {}", err.trim()));
    }
    let mut out = output.stdout;
    let cut = out.len() > MAX_OUTPUT;
    out.truncate(MAX_OUTPUT);
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if cut {
        text.push_str(&format!(
            "\n[output cut at {MAX_OUTPUT} bytes: narrow the command]\n"
        ));
    }
    CallToolResult::text(text)
}

const NOTE: &str = "in the repository under review and returns its output. Reads committed \
                    history only; nothing is written.";

/// The server's four tools, each reading `root`.
pub fn router(root: PathBuf) -> McpRouter {
    let log = {
        let root = root.clone();
        ToolBuilder::new("log")
            .description(format!("Runs `git log` {NOTE}"))
            .read_only_safe()
            .handler(move |a: LogArgs| {
                let root = root.clone();
                async move { Ok(run_git(root, log_args(&a)).await) }
            })
            .build()
    };
    let show = {
        let root = root.clone();
        ToolBuilder::new("show")
            .description(format!("Runs `git show` {NOTE}"))
            .read_only_safe()
            .handler(move |a: ShowArgs| {
                let root = root.clone();
                async move { Ok(run_git(root, show_args(&a)).await) }
            })
            .build()
    };
    let blame = {
        let root = root.clone();
        ToolBuilder::new("blame")
            .description(format!("Runs `git blame` {NOTE}"))
            .read_only_safe()
            .handler(move |a: BlameArgs| {
                let root = root.clone();
                async move { Ok(run_git(root, blame_args(&a)).await) }
            })
            .build()
    };
    let diff = ToolBuilder::new("diff")
        .description(format!("Runs `git diff` between two revisions {NOTE}"))
        .read_only_safe()
        .handler(move |a: DiffArgs| {
            let root = root.clone();
            async move { Ok(run_git(root, diff_args(&a)).await) }
        })
        .build();
    McpRouter::new()
        .server_info("secondo-git", env!("CARGO_PKG_VERSION"))
        .tool(log)
        .tool(show)
        .tool(blame)
        .tool(diff)
}

/// Serve over stdio until the client closes stdin.
pub async fn run(root: PathBuf) -> Result<(), tower_mcp::BoxError> {
    StdioTransport::new(router(root)).run().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revisions_and_paths_cannot_become_options_or_leave_the_repository() {
        for bad in ["-p", "--output=x", "", "--"] {
            assert!(rev(bad).is_err(), "{bad}");
        }
        assert!(rev("HEAD~3..HEAD").is_ok());
        assert!(rev("HEAD:src/a.rs").is_ok());
        for bad in ["/etc/passwd", "../x", "a/../../x", "", ":(top)x"] {
            assert!(path(bad).is_err(), "{bad}");
        }
        assert!(path("src/a.rs").is_ok());
        assert!(path("--output=x").is_ok(), "after `--` it is a path");
    }

    #[test]
    fn commands_are_built_from_fixed_options_with_revisions_before_the_separator() {
        let log = log_args(&LogArgs {
            paths: vec!["src/a.rs".into()],
            oneline: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            log,
            [
                "log",
                "--no-ext-diff",
                "--no-textconv",
                "--no-show-signature",
                "--no-color",
                "--max-count=50",
                "--format=%h %s",
                "HEAD",
                "--",
                "src/a.rs"
            ]
        );
        let blame = blame_args(&BlameArgs {
            path: "a.rs".into(),
            start_line: Some(3),
            end_line: Some(5),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            blame,
            ["blame", "--no-textconv", "-L3,5", "HEAD", "--", "a.rs"]
        );
        let diff = diff_args(&DiffArgs {
            from: "HEAD~1".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(&diff[diff.len() - 3..], ["HEAD~1", "HEAD", "--"]);
        let many = log_args(&LogArgs {
            max_count: Some(100_000),
            ..Default::default()
        })
        .unwrap();
        assert!(many.contains(&"--max-count=500".to_string()));
        assert!(
            blame_args(&BlameArgs {
                path: "/etc/passwd".into(),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            diff_args(&DiffArgs {
                from: "--output=x".into(),
                ..Default::default()
            })
            .is_err()
        );
    }

    fn text(r: &CallToolResult) -> String {
        serde_json::to_value(r).unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn the_tools_read_history() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        let commit = |msg: &str| {
            git(&[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "-m",
                msg,
            ]);
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        git(&["add", "a.txt"]);
        commit("first commit");
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        git(&["add", "a.txt"]);
        commit("second commit");

        let log = run_git(
            root.clone(),
            log_args(&LogArgs {
                oneline: true,
                ..Default::default()
            }),
        )
        .await;
        assert!(!log.is_error, "{log:?}");
        assert!(text(&log).contains("first commit"), "{}", text(&log));
        assert!(text(&log).contains("second commit"));
        let blame = run_git(
            root.clone(),
            blame_args(&BlameArgs {
                path: "a.txt".into(),
                ..Default::default()
            }),
        )
        .await;
        assert!(text(&blame).contains("two"), "{blame:?}");
        let diff = run_git(
            root.clone(),
            diff_args(&DiffArgs {
                from: "HEAD~1".into(),
                ..Default::default()
            }),
        )
        .await;
        assert!(text(&diff).contains("+two"), "{diff:?}");
        let show = run_git(
            root.clone(),
            show_args(&ShowArgs {
                rev: "HEAD~1:a.txt".into(),
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(text(&show), "one\n");
        let bad = run_git(
            root.clone(),
            show_args(&ShowArgs {
                rev: "no-such-rev".into(),
                ..Default::default()
            }),
        )
        .await;
        assert!(bad.is_error);
    }
}
