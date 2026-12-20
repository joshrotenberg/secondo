//! `secondo git-reads --root <dir>`: a small MCP server that a Claude Code
//! review runs (issue 153). Its tools run `git log`, `git show`, `git blame`
//! and `git diff` in the review's snapshot, so the reviewer can check the
//! history of the code without a shell.
//!
//! Secondo runs git itself, without a shell, with external diff and text
//! conversion helpers off, the pager off, no fsmonitor and no optional
//! locks. Options that write a file (`--output`) or read outside the
//! repository (`--no-index`) are refused, including the abbreviations git
//! accepts. Output is capped and each command has a time limit.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tower_mcp::{CallToolResult, McpRouter, StdioTransport, ToolBuilder};

/// The git commands the server runs, each a tool of the same name.
pub const COMMANDS: [&str; 4] = ["log", "show", "blame", "diff"];

/// The most output returned from one command.
const MAX_OUTPUT: usize = 256 * 1024;

/// How long one command may run.
const TIME_LIMIT: Duration = Duration::from_secs(30);

/// Long options refused in any spelling git accepts: the full name, a
/// unique abbreviation (`--out`), or with a value (`--output=x`).
/// `--output` writes a file; `--ext-diff` and `--textconv` run helpers;
/// `--no-index` reads paths outside the repository; `--exec` names a program.
const REFUSED: [&str; 5] = [
    "--output",
    "--ext-diff",
    "--textconv",
    "--no-index",
    "--exec",
];

/// Abbreviations shorter than this are ambiguous among git's own options,
/// so git rejects them; `--o` matches `--oneline` and `--output`.
const MIN_ABBREV: usize = 4;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GitArgs {
    /// Arguments after the git command, one per item, such as
    /// `["--oneline", "-20", "--", "src/lib.rs"]`.
    #[serde(default)]
    args: Vec<String>,
}

/// Why an argument is refused, or `None` if it may be passed.
pub fn refused(arg: &str) -> Option<&'static str> {
    // After `--`, arguments are paths, which git does not parse as options.
    let name = arg.split('=').next().unwrap_or(arg);
    if !name.starts_with("--") {
        return None;
    }
    REFUSED
        .iter()
        .copied()
        .find(|opt| name.starts_with(opt) || (name.len() >= MIN_ABBREV && opt.starts_with(name)))
}

/// The full git argument list for `command` with the caller's `args`.
pub fn git_args(command: &str, args: &[String]) -> Result<Vec<String>, String> {
    if !COMMANDS.contains(&command) {
        return Err(format!("`git {command}` is not allowed"));
    }
    let mut paths = false;
    for arg in args {
        if paths {
            continue;
        }
        if arg == "--" {
            paths = true;
            continue;
        }
        if let Some(opt) = refused(arg) {
            return Err(format!(
                "`{arg}` is refused: `{opt}` is not allowed in a review"
            ));
        }
    }
    let mut out: Vec<String> = [
        "--no-pager",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.pager=cat",
        "-c",
        "diff.external=",
        command,
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    // Flags go before the caller's arguments, so a `--` there keeps them.
    if command == "blame" {
        out.push("--no-textconv".into());
    } else {
        out.extend(["--no-ext-diff".into(), "--no-textconv".into()]);
    }
    out.extend(args.iter().cloned());
    Ok(out)
}

/// Run one git command in `root` and return its output, or why it failed.
async fn run_git(root: &Path, command: &str, args: &[String]) -> CallToolResult {
    let argv = match git_args(command, args) {
        Ok(argv) => argv,
        Err(e) => return CallToolResult::error(e),
    };
    let child = tokio::process::Command::new("git")
        .args(&argv)
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_PAGER")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return CallToolResult::error(format!("could not run git: {e}")),
    };
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let read = async {
        let mut out = Vec::new();
        // Read one byte past the cap to know whether output was cut.
        let mut limited = (&mut stdout).take(MAX_OUTPUT as u64 + 1);
        limited.read_to_end(&mut out).await?;
        let mut err = Vec::new();
        (&mut stderr).take(16 * 1024).read_to_end(&mut err).await?;
        Ok::<_, std::io::Error>((out, err))
    };
    let (mut out, err) = match tokio::time::timeout(TIME_LIMIT, read).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return CallToolResult::error(format!("could not read git output: {e}")),
        Err(_) => {
            return CallToolResult::error(format!(
                "`git {command}` took longer than {} s and was stopped",
                TIME_LIMIT.as_secs()
            ));
        }
    };
    let cut = out.len() > MAX_OUTPUT;
    out.truncate(MAX_OUTPUT);
    // Output past the cap is not read; stop git rather than wait for it.
    if cut {
        let _ = child.kill().await;
    }
    let status = child.wait().await;
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if cut {
        text.push_str(&format!(
            "\n[output cut at {MAX_OUTPUT} bytes: narrow the command]\n"
        ));
    } else if !status.as_ref().is_ok_and(std::process::ExitStatus::success) {
        let err = String::from_utf8_lossy(&err);
        return CallToolResult::error(format!("`git {command}` failed: {}", err.trim()));
    }
    CallToolResult::text(text)
}

/// The server's tools, each running one git command in `root`.
pub fn router(root: PathBuf) -> McpRouter {
    let mut router = McpRouter::new().server_info("secondo-git", env!("CARGO_PKG_VERSION"));
    for command in COMMANDS {
        let root = root.clone();
        let tool = ToolBuilder::new(command)
            .description(format!(
                "Runs `git {command}` with the given arguments in the repository under review \
                 and returns its output. Read only: options that write files or run helpers \
                 are refused."
            ))
            .read_only_safe()
            .handler(move |input: GitArgs| {
                let root = root.clone();
                async move { Ok(run_git(&root, command, &input.args).await) }
            })
            .build();
        router = router.tool(tool);
    }
    router
}

/// Serve over stdio until the client closes stdin.
pub async fn run(root: PathBuf) -> Result<(), tower_mcp::BoxError> {
    StdioTransport::new(router(root)).run().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn options_that_write_or_run_helpers_are_refused_in_any_spelling() {
        for arg in [
            "--output=x",
            "--output",
            "--outp=x",
            "--outp",
            "--ext-diff",
            "--ext-d",
            "--textconv",
            "--textc",
            "--no-index",
            "--no-ind",
            "--exec=x",
        ] {
            assert!(refused(arg).is_some(), "{arg}");
        }
        for arg in [
            "--oneline",
            "--stat",
            "-p",
            "-L10,20:src/a.rs",
            "HEAD~3..HEAD",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
        ] {
            assert_eq!(refused(arg), None, "{arg}");
        }
    }

    #[test]
    fn git_args_turn_off_helpers_and_keep_paths_after_the_separator() {
        let args = git_args("diff", &strings(&["HEAD~1", "--", "--output=x"])).unwrap();
        assert_eq!(
            args,
            strings(&[
                "--no-pager",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.pager=cat",
                "-c",
                "diff.external=",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "HEAD~1",
                "--",
                "--output=x",
            ])
        );
        let blame = git_args("blame", &strings(&["a.rs"])).unwrap();
        assert!(blame.contains(&"--no-textconv".to_string()));
        assert!(!blame.contains(&"--no-ext-diff".to_string()));
        assert!(git_args("diff", &strings(&["--output=x"])).is_err());
        assert!(git_args("commit", &[]).is_err());
    }

    #[tokio::test]
    async fn the_tools_read_history_and_refuse_writes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        git(&["add", "a.txt"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "-m",
            "first commit",
        ]);
        let text = |r: &CallToolResult| {
            serde_json::to_value(r).unwrap()["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let log = run_git(root, "log", &strings(&["--oneline"])).await;
        assert!(!log.is_error, "{log:?}");
        assert!(text(&log).contains("first commit"));
        let blame = run_git(root, "blame", &strings(&["a.txt"])).await;
        assert!(text(&blame).contains("one"), "{blame:?}");

        let write = run_git(root, "diff", &strings(&["--output=out.txt"])).await;
        assert!(write.is_error);
        assert!(!root.join("out.txt").exists());
        let bad = run_git(root, "show", &strings(&["no-such-rev"])).await;
        assert!(bad.is_error);
    }
}
