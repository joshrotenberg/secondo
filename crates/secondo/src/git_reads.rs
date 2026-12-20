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
//!
//! It also serves `read`, `grep` and `glob` over the snapshot, in place of
//! Claude Code's built-in file tools, which read any file the user can
//! (issue 363). `read` opens only files inside the snapshot, after
//! symlinks are resolved, and the files given with `--file` (the review's
//! diff); `grep` and `glob` go through git, which stays in the worktree.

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
    git_capped(root, args, MAX_OUTPUT).await
}

/// [`git`] with its own output cap.
async fn git_capped(root: &Path, args: &[String], cap: usize) -> Result<Vec<u8>, String> {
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
            if buf.len() > cap {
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
    if out.len() > cap {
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
        let err = String::from_utf8_lossy(&err).trim().to_string();
        // `git grep` finding nothing exits 1 and says nothing; other silent
        // failures say how git exited.
        return Err(match (err.is_empty(), status.code()) {
            (true, Some(1)) => String::new(),
            (true, _) => format!("git stopped ({status})"),
            (false, _) => err,
        });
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

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadArgs {
    /// The file: relative to the repository root, or the review's diff
    /// file by the path the prompt gives.
    pub path: String,
    /// First line to return (1-based); default 1.
    pub offset: Option<usize>,
    /// At most this many lines; default 2000.
    pub limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GrepArgs {
    /// A regular expression (extended syntax), or a fixed string with
    /// `fixed`.
    pub pattern: String,
    /// Only under this path, relative to the repository root.
    pub path: Option<String>,
    /// Match case-insensitively.
    #[serde(default)]
    pub ignore_case: bool,
    /// Take the pattern as a fixed string.
    #[serde(default)]
    pub fixed: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GlobArgs {
    /// A pattern such as `src/**/*.rs` or `*.toml`, matched against paths
    /// relative to the repository root; one without `/` matches file names
    /// in any directory. `*` and `?` stay within a directory, `**` spans
    /// directories.
    pub pattern: String,
    /// Only under this path, relative to the repository root.
    pub path: Option<String>,
}

/// The most of one line `read` shows.
const MAX_LINE: usize = 64 * 1024;

/// What `read` may open: a file in the snapshot, or one of `files` (the
/// review's diff), after symlinks are resolved. Anything else is refused,
/// existing or not.
/// What may be read beyond the root: named files exactly, and named
/// directories with what is under them. Resolved and classified once, when
/// the server starts, so a later rename or replacement cannot widen it.
#[derive(Debug, Clone, Default)]
pub struct Allowed {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl Allowed {
    /// The `--file` paths that exist, resolved.
    pub fn new(paths: &[PathBuf]) -> Allowed {
        let mut allowed = Allowed::default();
        for p in paths {
            let Ok(real) = std::fs::canonicalize(p) else {
                continue;
            };
            if real.is_dir() {
                allowed.dirs.push(real);
            } else {
                allowed.files.push(real);
            }
        }
        allowed
    }

    fn allows(&self, real: &Path) -> bool {
        self.files.iter().any(|f| f == real) || self.dirs.iter().any(|d| real.starts_with(d))
    }
}

fn confine(root: &Path, files: &Allowed, value: &str) -> Result<PathBuf, String> {
    let refused = || {
        format!(
            "`{value}` is refused: only files in the repository under review (or its \
             snapshot) and the files the job names can be read"
        )
    };
    if value.is_empty() || value.contains('\0') {
        return Err(refused());
    }
    let given = Path::new(value);
    let candidate = if given.is_absolute() {
        given.to_path_buf()
    } else {
        root.join(given)
    };
    let Ok(real) = std::fs::canonicalize(&candidate) else {
        // Say a file is missing only where its directory is in the
        // snapshot, so nothing is told about what lies outside it.
        let parent_inside = candidate
            .parent()
            .and_then(|d| std::fs::canonicalize(d).ok())
            .is_some_and(|d| d.starts_with(root));
        return Err(
            if !given.is_absolute() && path(value).is_ok() && parent_inside {
                format!("`{value}` does not exist")
            } else {
                refused()
            },
        );
    };
    // `root` and `files` were resolved once, when the server started.
    let allowed = real.starts_with(root) || files.allows(&real);
    if allowed { Ok(real) } else { Err(refused()) }
}

/// `read`: lines of a file, numbered.
fn read_file(root: &Path, files: &Allowed, a: &ReadArgs) -> CallToolResult {
    let file = match confine(root, files, &a.path) {
        Ok(f) => f,
        Err(e) => return CallToolResult::error(e),
    };
    // Checked before opening, so a named pipe is never opened (the open
    // would wait for a writer); then opened once, and checked and read
    // through that handle.
    if !std::fs::metadata(&file).is_ok_and(|m| m.is_file()) {
        return CallToolResult::error(format!("`{}` is not a file", a.path));
    }
    let opened = std::fs::File::open(&file).and_then(|f| f.metadata().map(|m| (f, m)));
    let handle = match opened {
        Ok((_, m)) if !m.is_file() => {
            return CallToolResult::error(format!("`{}` is not a file", a.path));
        }
        Ok((f, _)) => f,
        Err(e) => return CallToolResult::error(format!("`{}`: {e}", a.path)),
    };
    // Read line by line, so a large file (a big diff) can be paged.
    use std::io::BufRead;
    let start = a.offset.unwrap_or(1).max(1);
    let limit = a.limit.unwrap_or(2000).max(1);
    let mut out = String::new();
    let mut shown = 0;
    let mut lines = 0;
    let mut reader = std::io::BufReader::new(handle);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => return CallToolResult::error(format!("`{}`: {e}", a.path)),
        }
        lines += 1;
        if lines < start {
            continue;
        }
        let full = buf.len();
        let cut_line = full > MAX_LINE;
        let line = String::from_utf8_lossy(&buf[..full.min(MAX_LINE)]);
        let line = line.trim_end_matches(['\n', '\r']);
        let line = if cut_line {
            format!("{line} [line cut: {full} bytes; the rest is not shown, use grep on it]")
        } else {
            line.to_string()
        };
        if out.len() + line.len() > MAX_OUTPUT {
            out.push_str(&format!(
                "[output cut at {MAX_OUTPUT} bytes, after line {}: read on with offset]\n",
                lines - 1
            ));
            break;
        }
        out.push_str(&format!("{lines:>6}\t{line}\n"));
        shown += 1;
        if shown == limit {
            break;
        }
    }
    if shown == 0 && out.is_empty() {
        out = format!("(no lines from line {start}; the file has {lines})\n");
    }
    CallToolResult::text(out)
}

/// `git grep` arguments. `plain`: the root is not a git work tree, so its
/// files are searched as files (`--no-index`).
pub fn grep_args(a: &GrepArgs, plain: bool) -> Result<Vec<String>, String> {
    if a.pattern.is_empty() || a.pattern.contains('\0') {
        return Err("give a pattern".into());
    }
    let mode: &[&str] = if plain {
        &["--no-index"]
    } else {
        // `submodule.recurse` would turn recursion on, which git refuses
        // with `--untracked`.
        &["--no-recurse-submodules", "--untracked"]
    };
    let mut out: Vec<String> = ["grep"]
        .iter()
        .chain(mode)
        .chain(&["--line-number", "-I", "--no-color", "--no-textconv"])
        .map(|s| s.to_string())
        .collect();
    if a.ignore_case {
        out.push("--ignore-case".into());
    }
    out.push(
        if a.fixed {
            "--fixed-strings"
        } else {
            "--extended-regexp"
        }
        .into(),
    );
    // After `-e`, the pattern cannot be an option.
    out.extend(["-e".into(), a.pattern.clone(), "--".into()]);
    if let Some(p) = &a.path {
        out.push(path(p)?);
    }
    Ok(out)
}

/// `grep`: matching lines in the snapshot's files, as `path:line:text`.
async fn grep(root: PathBuf, a: GrepArgs) -> CallToolResult {
    // Outside git (a challenge of a plain directory), the files are
    // searched as files.
    let args = match grep_args(&a, !in_git_tree(&root).await) {
        Ok(a) => a,
        Err(e) => return CallToolResult::error(e),
    };
    match git(&root, &args).await {
        Ok(out) => capped(out),
        // git grep exits 1, saying nothing, when nothing matches.
        Err(e) if e.is_empty() => CallToolResult::text("No matches.\n"),
        Err(e) => CallToolResult::error(format!("grep failed: {e}")),
    }
}

/// Whether `name` matches the glob `pat`: `*` and `?` within a directory,
/// `**` across them (`**/` also matches no directory). Dynamic
/// programming over pattern and name positions, so the work is bounded
/// by their product.
pub fn glob_match(pat: &[u8], name: &[u8]) -> bool {
    // ok[j]: the pattern so far matches name[..j].
    let mut ok = vec![false; name.len() + 1];
    ok[0] = true;
    let mut i = 0;
    while i < pat.len() {
        let mut next = vec![false; name.len() + 1];
        if pat[i] == b'*' && pat.get(i + 1) == Some(&b'*') {
            // `**` spans anything; `**/` also matches nothing.
            let slash = pat.get(i + 2) == Some(&b'/');
            let mut any = false;
            for j in 0..=name.len() {
                any |= ok[j];
                next[j] = any;
            }
            if slash {
                // `**/` as a whole: nothing, or anything ending in `/`.
                let mut after = vec![false; name.len() + 1];
                for j in 0..=name.len() {
                    after[j] = ok[j] || (j > 0 && name[j - 1] == b'/' && next[j - 1]);
                }
                next = after;
                i += 3;
            } else {
                i += 2;
            }
        } else if pat[i] == b'*' {
            let mut run = false;
            for j in 0..=name.len() {
                run = ok[j] || (run && j > 0 && name[j - 1] != b'/');
                next[j] = run;
            }
            i += 1;
        } else {
            for j in 1..=name.len() {
                let c = name[j - 1];
                next[j] = ok[j - 1]
                    && (if pat[i] == b'?' {
                        c != b'/'
                    } else {
                        c == pat[i]
                    });
            }
            i += 1;
        }
        ok = next;
    }
    ok[name.len()]
}

/// Whether `root` is in a git work tree.
async fn in_git_tree(root: &Path) -> bool {
    git(
        root,
        &["rev-parse".to_string(), "--is-inside-work-tree".to_string()],
    )
    .await
    .is_ok_and(|o| o.trim_ascii() == b"true")
}

/// The most directory entries one walk looks at.
const MAX_WALK: usize = 500_000;

/// The files at or under `start`, as `/`-separated paths relative to
/// `base`, each ended by NUL, like `git ls-files -z`. Symlinks are not
/// followed (`start` is already resolved) and `.git` is skipped. The flag
/// says the walk stopped early: past `cap` bytes, `MAX_WALK` entries, or
/// `TIME_LIMIT`.
fn walk_files(base: &Path, start: &Path, cap: usize) -> Result<(Vec<u8>, bool), String> {
    let deadline = std::time::Instant::now() + TIME_LIMIT;
    let mut out = Vec::new();
    let push = |p: &Path, out: &mut Vec<u8>| {
        if let Ok(rel) = p.strip_prefix(base) {
            let parts: Vec<_> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect();
            out.extend_from_slice(parts.join("/").as_bytes());
            out.push(0);
        }
    };
    if start.is_file() {
        push(start, &mut out);
        return Ok((out, false));
    }
    // The scope itself must be listable; a directory below it that cannot
    // be makes the list partial.
    let mut queue = vec![start.to_path_buf()];
    let mut seen = 0;
    let mut partial = false;
    let mut top = true;
    while let Some(dir) = queue.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if top => return Err(e.to_string()),
            Err(_) => {
                partial = true;
                continue;
            }
        };
        top = false;
        for entry in entries {
            let Ok(entry) = entry else {
                partial = true;
                continue;
            };
            seen += 1;
            if seen > MAX_WALK || out.len() > cap || std::time::Instant::now() > deadline {
                return Ok((out, true));
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if entry.file_name() != ".git" {
                    queue.push(entry.path());
                }
            } else if kind.is_file() {
                push(&entry.path(), &mut out);
            }
        }
    }
    Ok((out, partial))
}

/// The most paths `glob` lists.
const MAX_GLOB: usize = 2000;

/// The most of git's file list `glob` searches.
const MAX_LIST: usize = 64 * 1024 * 1024;

/// The longest glob pattern.
const MAX_PATTERN: usize = 1024;

/// `glob`: the snapshot's files whose paths match, one per line.
async fn glob(root: PathBuf, allowed: Allowed, a: GlobArgs) -> CallToolResult {
    if a.pattern.is_empty() || a.pattern.contains('\0') {
        return CallToolResult::error("give a pattern");
    }
    if a.pattern.len() > MAX_PATTERN {
        return CallToolResult::error(format!("give a pattern of at most {MAX_PATTERN} bytes"));
    }
    let mut args: Vec<String> = [
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.push("--".into());
    // A path in the root is listed relative to it; a directory a challenge
    // names outside it is walked and listed by its full path.
    // With no path, git lists the root's files (ignored ones left out).
    // A path, in the root or a directory a challenge names outside it, is
    // walked on disk, confined like `read`, so a named directory git
    // ignores is still listed. Outside the root, results are full paths.
    let scope = match &a.path {
        None => None,
        Some(p) => match confine(&root, &allowed, p) {
            Ok(real) => Some(real),
            Err(e) => return CallToolResult::error(e),
        },
    };
    let outside = scope.as_ref().filter(|s| !s.starts_with(&root)).cloned();
    let listed = if scope.is_none() && in_git_tree(&root).await {
        git_capped(&root, &args, MAX_LIST).await.map(|o| (o, false))
    } else {
        let start = scope.clone().unwrap_or_else(|| root.clone());
        let base = outside.clone().unwrap_or_else(|| root.clone());
        match tokio::task::spawn_blocking(move || walk_files(&base, &start, MAX_LIST)).await {
            Ok(r) => r,
            Err(e) => Err(e.to_string()),
        }
    };
    let (mut out, walk_cut) = match listed {
        Ok(o) => o,
        Err(e) => return CallToolResult::error(format!("could not list files: {e}")),
    };
    let cut = walk_cut || out.len() > MAX_LIST;
    if cut {
        // The last record may be part of a path.
        let end = out.iter().rposition(|b| *b == 0).unwrap_or(0);
        out.truncate(end);
    }
    let pat = a.pattern.trim_start_matches("./").as_bytes();
    let by_name = !pat.contains(&b'/');
    let mut seen = std::collections::BTreeSet::new();
    // Matching has a time budget too.
    let deadline = std::time::Instant::now() + TIME_LIMIT;
    let mut stopped = false;
    for entry in out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        if std::time::Instant::now() > deadline {
            stopped = true;
            break;
        }
        let name = if by_name {
            entry.rsplit(|b| *b == b'/').next().unwrap_or(entry)
        } else {
            entry
        };
        if glob_match(pat, name) {
            let rel = String::from_utf8_lossy(entry);
            seen.insert(match &outside {
                // Joined natively, so `read` can open it on any platform.
                Some(dir) => dir.join(rel.as_ref()).display().to_string(),
                None => rel.into_owned(),
            });
        }
    }
    let total = seen.len();
    let mut text: String = seen.into_iter().take(MAX_GLOB).map(|p| p + "\n").collect();
    if total == 0 && !stopped {
        text.push_str("No files match.\n");
    }
    if stopped {
        text.push_str(&format!(
            "[matching stopped after {} s: give a path or a simpler pattern]\n",
            TIME_LIMIT.as_secs()
        ));
    }
    if total > MAX_GLOB {
        text.push_str(&format!(
            "[{} more: narrow the pattern]\n",
            total - MAX_GLOB
        ));
    }
    if cut {
        text.push_str(&format!(
            "[only part of the file list (at most {} MiB) was searched: give a path]\n",
            MAX_LIST / 1024 / 1024
        ));
    }
    CallToolResult::text(text)
}

/// Output as text, cut at [`MAX_OUTPUT`].
fn capped(mut out: Vec<u8>) -> CallToolResult {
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

/// The server's tools, each reading `root`; `read` may also open `files`.
pub fn router(root: PathBuf, files: Vec<PathBuf>) -> McpRouter {
    // Resolved once, so a later rename cannot widen what `read` allows.
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let files = Allowed::new(&files);
    let read = {
        let (root, files) = (root.clone(), files.clone());
        ToolBuilder::new("read")
            .description(
                "Reads a file in the snapshot under review (path relative to the repository \
                 root), or the review's diff file, as numbered lines. Nothing outside them \
                 can be read.",
            )
            .read_only_safe()
            .handler(move |a: ReadArgs| {
                let (root, files) = (root.clone(), files.clone());
                async move { Ok(read_file(&root, &files, &a)) }
            })
            .build()
    };
    let grep = {
        let root = root.clone();
        ToolBuilder::new("grep")
            .description(
                "Searches the files of the snapshot under review (`git grep`) and returns \
                 matching lines as path:line:text.",
            )
            .read_only_safe()
            .handler(move |a: GrepArgs| {
                let root = root.clone();
                async move { Ok(grep(root, a).await) }
            })
            .build()
    };
    let glob = {
        let root = root.clone();
        ToolBuilder::new("glob")
            .description(
                "Lists the files of the snapshot under review whose paths match a pattern.",
            )
            .read_only_safe()
            .handler(move |a: GlobArgs| {
                let (root, files) = (root.clone(), files.clone());
                async move { Ok(glob(root, files, a).await) }
            })
            .build()
    };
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
        .tool(read)
        .tool(grep)
        .tool(glob)
}

/// Serve over stdio until the client closes stdin.
pub async fn run(root: PathBuf, files: Vec<PathBuf>) -> Result<(), tower_mcp::BoxError> {
    StdioTransport::new(router(root, files)).run().await?;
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

    #[test]
    fn globs_keep_star_within_a_directory() {
        let m = |p: &str, n: &str| glob_match(p.as_bytes(), n.as_bytes());
        assert!(m("*.rs", "a.rs"));
        assert!(!m("*.rs", "src/a.rs"));
        assert!(m("src/*.rs", "src/a.rs"));
        assert!(!m("src/*.rs", "src/x/a.rs"));
        assert!(m("src/**/*.rs", "src/a.rs"));
        assert!(m("src/**/*.rs", "src/x/y/a.rs"));
        assert!(m("**", "any/thing"));
        assert!(m("a?c", "abc"));
        assert!(!m("a?c", "a/c"));
        assert!(m("**/x", "x"));
        assert!(!m("**/x", "ax"));
        // Bounded work on a pattern that fails late.
        let long = "a".repeat(5000);
        assert!(!m(&"*a".repeat(500), &format!("{long}b")));
    }

    /// The file tools read the snapshot and the diff, and nothing else:
    /// no absolute path, `..`, or symlink out of it (#363).
    #[tokio::test]
    async fn the_file_tools_stay_in_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("snap");
        std::fs::create_dir_all(root.join("src")).unwrap();
        // As `router` resolves them.
        let root = std::fs::canonicalize(&root).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("canary.txt"), "CANARY-outside\n").unwrap();
        let diff = dir.path().join("diff.patch");
        std::fs::write(&diff, "+change\n").unwrap();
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
        git(&["init", "-q", "-b", "main"]);
        // Would turn on recursion, which git refuses with --untracked.
        git(&["config", "submodule.recurse", "true"]);
        std::fs::write(root.join("src/a.rs"), "fn a() {}\n// CANARY-inside\n").unwrap();
        std::fs::write(root.join("new.txt"), "CANARY-untracked\n").unwrap();
        git(&["add", "src/a.rs"]);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("out-dir")).unwrap();
            std::os::unix::fs::symlink(outside.join("canary.txt"), root.join("out-file")).unwrap();
        }
        let files = Allowed::new(std::slice::from_ref(&diff));
        let read = |p: &str| {
            read_file(
                &root,
                &files,
                &ReadArgs {
                    path: p.to_string(),
                    ..Default::default()
                },
            )
        };
        let ok = read("src/a.rs");
        assert!(!ok.is_error, "{ok:?}");
        assert!(text(&ok).contains("     1\tfn a() {}"), "{}", text(&ok));
        let d = read(&diff.display().to_string());
        assert!(text(&d).contains("+change"), "{d:?}");
        // Paged by line.
        let second = read_file(
            &root,
            &files,
            &ReadArgs {
                path: "src/a.rs".into(),
                offset: Some(2),
                limit: Some(1),
            },
        );
        assert_eq!(text(&second), "     2\t// CANARY-inside\n");
        let canary = outside.join("canary.txt").display().to_string();
        let mut refused = vec![canary.clone(), "../outside/canary.txt".to_string()];
        if let Some(home) = std::env::var_os("HOME") {
            refused.push(PathBuf::from(home).join(".gitconfig").display().to_string());
        }
        refused.push("/etc/hosts".to_string());
        if cfg!(unix) {
            refused.extend(["out-file".to_string(), "out-dir/canary.txt".to_string()]);
        }
        for p in &refused {
            let r = read(p);
            assert!(r.is_error, "{p}: {r:?}");
            assert!(!text(&r).contains("CANARY"), "{p}");
        }
        let grep = |pattern: &str, path: Option<&str>| {
            grep(
                root.clone(),
                GrepArgs {
                    pattern: pattern.to_string(),
                    path: path.map(str::to_string),
                    ..Default::default()
                },
            )
        };
        let found = text(&grep("CANARY", None).await);
        assert!(found.contains("src/a.rs:2:"), "{found}");
        assert!(found.contains("new.txt:1:"), "untracked files too: {found}");
        assert!(!found.contains("outside"), "{found}");
        assert!(grep("CANARY", Some("../outside")).await.is_error);
        assert!(grep("CANARY", Some(&canary)).await.is_error);
        assert_eq!(text(&grep("no-such-text", None).await), "No matches.\n");
        let glob = |pattern: &str| {
            glob(
                root.clone(),
                Allowed::default(),
                GlobArgs {
                    pattern: pattern.to_string(),
                    path: None,
                },
            )
        };
        let rs = text(&glob("*.rs").await);
        assert_eq!(rs, "src/a.rs\n");
        // A directory git ignores is listed when named.
        std::fs::write(root.join(".gitignore"), "build/\n").unwrap();
        std::fs::create_dir(root.join("build")).unwrap();
        std::fs::write(root.join("build/out.rs"), "x\n").unwrap();
        assert_eq!(text(&glob("*.rs").await), "src/a.rs\n");
        let named = super::glob(
            root.clone(),
            Allowed::default(),
            GlobArgs {
                pattern: "*.rs".into(),
                path: Some("build".into()),
            },
        )
        .await;
        assert_eq!(text(&named), "build/out.rs\n", "{named:?}");
        let txt = text(&glob("**/*.txt").await);
        assert!(txt.contains("new.txt") && !txt.contains("canary"), "{txt}");
    }

    /// A challenge of a plain directory, with a path it names outside it:
    /// grep and glob work without git, and `read` reaches a named
    /// directory's files and nothing beside it (#374).
    #[tokio::test]
    async fn a_challenge_reads_a_plain_directory_and_the_paths_it_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("plain");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".git-not")).unwrap();
        std::fs::write(root.join("src/a.rs"), "// NEEDLE here\n// --untracked\n").unwrap();
        let named = dir.path().join("named");
        std::fs::create_dir(&named).unwrap();
        std::fs::write(named.join("doc.md"), "NAMED\n").unwrap();
        std::fs::write(dir.path().join("canary.txt"), "CANARY\n").unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let files = Allowed::new(std::slice::from_ref(&named));
        let read = |p: &str| {
            read_file(
                &root,
                &files,
                &ReadArgs {
                    path: p.to_string(),
                    ..Default::default()
                },
            )
        };
        let doc = read(&named.join("doc.md").display().to_string());
        assert!(text(&doc).contains("NAMED"), "{doc:?}");
        let canary = read(&dir.path().join("canary.txt").display().to_string());
        assert!(canary.is_error && !text(&canary).contains("CANARY"));
        let found = text(
            &grep(
                root.clone(),
                GrepArgs {
                    pattern: "NEEDLE".into(),
                    ..Default::default()
                },
            )
            .await,
        );
        assert!(found.contains("src/a.rs:1:"), "{found}");
        // A pattern that looks like a flag is searched as given.
        let flag = text(
            &grep(
                root.clone(),
                GrepArgs {
                    pattern: "--untracked".into(),
                    fixed: true,
                    ..Default::default()
                },
            )
            .await,
        );
        assert!(flag.contains("src/a.rs:2:"), "{flag}");
        let glob = |pattern: &str, path: Option<String>| {
            glob(
                root.clone(),
                files.clone(),
                GlobArgs {
                    pattern: pattern.into(),
                    path,
                },
            )
        };
        let rs = glob("src/*.rs", None).await;
        assert_eq!(text(&rs), "src/a.rs\n", "{rs:?}");
        // A file as the scope.
        assert_eq!(
            text(&glob("*.rs", Some("src/a.rs".into())).await),
            "src/a.rs\n"
        );
        // The named directory, by its full path.
        let named_real = std::fs::canonicalize(&named).unwrap();
        let md = text(&glob("*.md", Some(named.display().to_string())).await);
        assert_eq!(md, format!("{}\n", named_real.join("doc.md").display()));
        // Nothing else outside, directly or through a symlink.
        let up = glob("*", Some(dir.path().display().to_string())).await;
        assert!(up.is_error && !text(&up).contains("canary"), "{up:?}");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path(), root.join("up")).unwrap();
            let via = glob("*.txt", Some("up".into())).await;
            assert!(via.is_error && !text(&via).contains("canary"), "{via:?}");
            let all = text(&glob("*.txt", None).await);
            assert!(!all.contains("canary"), "{all}");
            // A named pipe is refused without being opened (which would
            // wait for a writer).
            let fifo = root.join("pipe");
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(read("pipe").is_error);
        }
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
