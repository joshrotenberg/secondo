//! `secondo git-reads --root <dir>`: a small MCP server that a Claude Code
//! review runs (issue 153). Its tools read the history of the review's
//! snapshot with `git log`, `git show`, `git blame` and `git diff`, so the
//! reviewer can check the code's history without a shell.
//!
//! The tools take typed fields, never raw git arguments: secondo builds
//! each command from a fixed option list, puts revisions before a `--` it
//! adds itself, and refuses a revision that starts with `-` and a path that
//! is absolute or leaves the repository. Each revision is resolved to a
//! commit first, so every read is of committed objects, never the working
//! tree or the index, and no clean filter runs. Git runs without a shell,
//! in this server's process group, with fsmonitor, optional locks,
//! external diff and text conversion helpers, signature checks, the pager
//! and fetches off. Output is capped and each command stops after
//! [`TIME_LIMIT`].

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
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

/// A revision as given, or why it is refused. It is resolved to a commit
/// before git sees it.
fn rev(value: &str) -> Result<String, String> {
    if value.is_empty()
        || value.starts_with('-')
        || value.contains('\0')
        || value.contains(':')
        || value.contains("..")
    {
        return Err(format!("`{value}` is not a revision"));
    }
    Ok(value.to_string())
}

/// A path inside the repository, or why it is refused.
fn path(value: &str) -> Result<String, String> {
    let p = Path::new(value);
    let inside = !value.is_empty()
        && !value.contains('\0')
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

/// One argument of a command, before its revisions are resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    /// Passed as is.
    Lit(String),
    /// A revision, passed as the commit it names.
    Commit(String),
    /// `a..b` or `a...b`, each side passed as the commit it names.
    Range(String, &'static str, String),
    /// `<rev>:<path>`, a file in a commit.
    File(String, String),
}

fn lits(values: &[&str]) -> Vec<Part> {
    values.iter().map(|s| Part::Lit((*s).to_string())).collect()
}

fn lit_paths(values: &[String]) -> Result<Vec<Part>, String> {
    Ok(paths(values)?.into_iter().map(Part::Lit).collect())
}

/// A revision or a range of two.
fn rev_or_range(value: &str) -> Result<Part, String> {
    for sep in ["...", ".."] {
        if let Some((a, b)) = value.split_once(sep) {
            let side = |s: &str| if s.is_empty() { rev("HEAD") } else { rev(s) };
            return Ok(Part::Range(side(a)?, sep, side(b)?));
        }
    }
    Ok(Part::Commit(rev(value)?))
}

/// Options every log and show gets: no helpers, no signature checks, no
/// color.
const NO_HELPERS: [&str; 4] = [
    "--no-ext-diff",
    "--no-textconv",
    "--no-show-signature",
    "--no-color",
];

pub fn log_args(a: &LogArgs) -> Result<Vec<Part>, String> {
    let count = a.max_count.unwrap_or(50).clamp(1, MAX_COUNT);
    let mut out = lits(&["log"]);
    out.extend(lits(&NO_HELPERS));
    out.push(Part::Lit(format!("--max-count={count}")));
    // Fixed formats, with no signature placeholders.
    let format = if a.oneline {
        "--format=%h %s"
    } else {
        "--format=medium"
    };
    out.extend(lits(&[format]));
    if a.patch {
        out.extend(lits(&["--patch"]));
    }
    if a.stat {
        out.extend(lits(&["--stat"]));
    }
    out.push(rev_or_range(a.rev.as_deref().unwrap_or("HEAD"))?);
    out.extend(lits(&["--"]));
    out.extend(lit_paths(&a.paths)?);
    Ok(out)
}

pub fn show_args(a: &ShowArgs) -> Result<Vec<Part>, String> {
    let mut out = lits(&["show"]);
    out.extend(lits(&NO_HELPERS));
    out.extend(lits(&["--format=medium"]));
    if a.stat {
        out.extend(lits(&["--stat"]));
    }
    match a.rev.split_once(':') {
        Some((r, p)) => out.push(Part::File(rev(r)?, path(p)?)),
        None => out.push(Part::Commit(rev(&a.rev)?)),
    }
    out.extend(lits(&["--"]));
    out.extend(lit_paths(&a.paths)?);
    Ok(out)
}

pub fn blame_args(a: &BlameArgs) -> Result<Vec<Part>, String> {
    // A configured ignore-revs file may not exist in an older snapshot,
    // and git fails on a missing one, so none is read.
    let mut out = lits(&["blame", "--no-textconv", "--no-ignore-revs-file"]);
    match (a.start_line, a.end_line) {
        (Some(s), Some(e)) if s >= 1 && e >= s => out.push(Part::Lit(format!("-L{s},{e}"))),
        (Some(s), None) if s >= 1 => out.push(Part::Lit(format!("-L{s},"))),
        (None, None) => {}
        _ => return Err("`start_line` and `end_line` must be 1 or more, in order".into()),
    }
    out.push(Part::Commit(rev(a.rev.as_deref().unwrap_or("HEAD"))?));
    out.extend(lits(&["--"]));
    out.push(Part::Lit(path(&a.path)?));
    Ok(out)
}

pub fn diff_args(a: &DiffArgs) -> Result<Vec<Part>, String> {
    let mut out = lits(&["diff", "--no-ext-diff", "--no-textconv", "--no-color"]);
    if a.stat {
        out.extend(lits(&["--stat"]));
    }
    out.push(Part::Commit(rev(&a.from)?));
    out.push(Part::Commit(rev(a.to.as_deref().unwrap_or("HEAD"))?));
    out.extend(lits(&["--"]));
    out.extend(lit_paths(&a.paths)?);
    Ok(out)
}

/// Repository variables a caller's environment could point elsewhere.
const SCRUBBED_ENV: [&str; 15] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_CONFIG_PARAMETERS",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
    // These conflict with --literal-pathspecs.
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
    "GIT_LITERAL_PATHSPECS",
];

/// Run git in `root` with secondo's read-only settings. Git stays in this
/// server's process group, so a cancelled review stops it with the
/// backend; a timeout or output past the cap kills it. Output is capped
/// while it is read.
async fn git(root: &Path, args: &[String]) -> Result<Vec<u8>, String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args([
        "--no-pager",
        "--literal-pathspecs",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.pager=cat",
        "-c",
        "diff.external=",
        "-c",
        "log.showSignature=false",
        "-c",
        "protocol.allow=never",
    ])
    .args(args)
    .current_dir(root)
    .env("GIT_OPTIONAL_LOCKS", "0")
    .env("GIT_TERMINAL_PROMPT", "0")
    .env("GIT_NO_LAZY_FETCH", "1")
    // An empty list allows no transport, on Git versions that ignore
    // GIT_NO_LAZY_FETCH and over any per-protocol config.
    .env("GIT_ALLOW_PROTOCOL", "")
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true);
    for name in SCRUBBED_ENV {
        cmd.env_remove(name);
    }
    let mut child = cmd.spawn().map_err(|e| format!("could not run git: {e}"))?;
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    // Stderr is drained on its own task so git never blocks on it; at most
    // 16 KiB of it is kept.
    let err = tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        while let Ok(n) = stderr.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            if buf.len() < 16 * 1024 {
                buf.extend_from_slice(&chunk[..n]);
            }
        }
        buf
    });
    // Stdout is read up to one chunk past the cap; past it, git is killed
    // rather than left blocked on a full pipe.
    let out = async {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = stdout.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > MAX_OUTPUT {
                break;
            }
        }
        Ok::<_, std::io::Error>(buf)
    };
    let out = match tokio::time::timeout(TIME_LIMIT, out).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            let _ = child.kill().await;
            return Err(format!("could not read git output: {e}"));
        }
        Err(_) => {
            let _ = child.kill().await;
            return Err(format!(
                "git took longer than {} s and was stopped",
                TIME_LIMIT.as_secs()
            ));
        }
    };
    if out.len() > MAX_OUTPUT {
        let _ = child.kill().await;
        return Ok(out);
    }
    let status = match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(Ok(s)) => s,
        _ => {
            let _ = child.kill().await;
            return Err("git did not exit after closing its output".into());
        }
    };
    if !status.success() {
        let err = tokio::time::timeout(Duration::from_secs(1), err)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        return Err(String::from_utf8_lossy(&err).trim().to_string());
    }
    Ok(out)
}

/// The commit `value` names, as an object id.
async fn commit(root: &Path, value: &str) -> Result<String, String> {
    let out = git(
        root,
        &[
            "rev-parse".into(),
            "--verify".into(),
            "--quiet".into(),
            "--end-of-options".into(),
            format!("{value}^{{commit}}"),
        ],
    )
    .await
    .map_err(|_| format!("`{value}` does not name a commit"))?;
    let oid = String::from_utf8_lossy(&out).trim().to_string();
    if oid.is_empty() || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("`{value}` does not name a commit"));
    }
    Ok(oid)
}

/// Resolve each revision in `parts` to a commit id.
async fn resolve(root: &Path, parts: Vec<Part>) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        out.push(match part {
            Part::Lit(s) => s,
            Part::Commit(r) => commit(root, &r).await?,
            Part::Range(a, sep, b) => {
                format!(
                    "{}{sep}{}",
                    commit(root, &a).await?,
                    commit(root, &b).await?
                )
            }
            Part::File(r, p) => format!("{}:{p}", commit(root, &r).await?),
        });
    }
    Ok(out)
}

/// Run one tool's command in `root` and return its output, or why it failed.
async fn run_git(root: PathBuf, parts: Result<Vec<Part>, String>) -> CallToolResult {
    let args = match parts {
        Ok(p) => match resolve(&root, p).await {
            Ok(a) => a,
            Err(e) => return CallToolResult::error(e),
        },
        Err(e) => return CallToolResult::error(e),
    };
    let command = args[0].clone();
    let mut out = match git(&root, &args).await {
        Ok(o) => o,
        Err(e) => return CallToolResult::error(format!("`git {command}` failed: {e}")),
    };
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
        for bad in ["-p", "--output=x", "", "--", ":a.rs", "HEAD:a.rs", "a..b"] {
            assert!(rev(bad).is_err(), "{bad}");
        }
        assert!(rev("HEAD~3").is_ok());
        for bad in ["/etc/passwd", "../x", "a/../../x", ""] {
            assert!(path(bad).is_err(), "{bad}");
        }
        assert!(path("src/a.rs").is_ok());
        assert!(path("--output=x").is_ok(), "after `--` it is a path");
        assert_eq!(
            rev_or_range("HEAD~3..").unwrap(),
            Part::Range("HEAD~3".into(), "..", "HEAD".into())
        );
        assert!(rev_or_range("--output=x..HEAD").is_err());
    }

    fn lit(parts: &[Part]) -> Vec<String> {
        parts
            .iter()
            .map(|p| match p {
                Part::Lit(s) => s.clone(),
                Part::Commit(r) => format!("<{r}>"),
                Part::Range(a, sep, b) => format!("<{a}>{sep}<{b}>"),
                Part::File(r, p) => format!("<{r}>:{p}"),
            })
            .collect()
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
            lit(&log),
            [
                "log",
                "--no-ext-diff",
                "--no-textconv",
                "--no-show-signature",
                "--no-color",
                "--max-count=50",
                "--format=%h %s",
                "<HEAD>",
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
            lit(&blame),
            [
                "blame",
                "--no-textconv",
                "--no-ignore-revs-file",
                "-L3,5",
                "<HEAD>",
                "--",
                "a.rs"
            ]
        );
        let diff = diff_args(&DiffArgs {
            from: "HEAD~1".into(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(&lit(&diff)[diff.len() - 3..], ["<HEAD~1>", "<HEAD>", "--"]);
        let show = show_args(&ShowArgs {
            rev: "HEAD~1:src/a.rs".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(lit(&show).contains(&"<HEAD~1>:src/a.rs".to_string()));
        assert!(
            show_args(&ShowArgs {
                rev: ":src/a.rs".into(),
                ..Default::default()
            })
            .is_err(),
            "an index entry is refused"
        );
        let many = log_args(&LogArgs {
            max_count: Some(100_000),
            ..Default::default()
        })
        .unwrap();
        assert!(lit(&many).contains(&"--max-count=500".to_string()));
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
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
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
        // A configured blame ignore file that the snapshot lacks.
        git(&["config", "blame.ignoreRevsFile", ".git-blame-ignore-revs"]);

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
        // A revision must name a commit: a blob cannot turn diff into a
        // comparison with a working-tree path.
        let blob = run_git(
            root.clone(),
            diff_args(&DiffArgs {
                from: "HEAD:a.txt".into(),
                to: Some("HEAD".into()),
                ..Default::default()
            }),
        )
        .await;
        assert!(blob.is_error);
        let tree = run_git(
            root.clone(),
            diff_args(&DiffArgs {
                from: "HEAD^{tree}".into(),
                ..Default::default()
            }),
        )
        .await;
        assert!(tree.is_error, "{tree:?}");
    }

    #[tokio::test]
    async fn output_past_the_cap_is_cut_without_waiting_for_git() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        run(&["init", "-q", "-b", "main"]);
        // Far past the cap, so git would block on a full pipe if the
        // reader stopped without killing it.
        std::fs::write(root.join("big.txt"), "x".repeat(4 * 1024 * 1024)).unwrap();
        run(&["add", "big.txt"]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            "big",
        ]);
        let started = std::time::Instant::now();
        let show = run_git(
            root.clone(),
            show_args(&ShowArgs {
                rev: "HEAD:big.txt".into(),
                ..Default::default()
            }),
        )
        .await;
        assert!(!show.is_error, "{show:?}");
        assert!(text(&show).contains("[output cut at"));
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
