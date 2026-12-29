//! Read-only jobs (ask, review, challenge): the process to run and the
//! parser for its output.

use std::path::{Path, PathBuf};

use secondo_core::{
    ErrorCode, ErrorInfo, Exit, OutputParser, Parsed, ProcessSpec, Resolved, SessionInfo, Usage,
};
use serde_json::{Map, Value, json};

use crate::{BackendKind, findings};

/// The sandbox ask jobs run under.
pub const ASK_SANDBOX: &str = "read_only";

/// `job.resolved.sandbox` when the CLI's own config decides.
pub const INHERIT_SANDBOX: &str = "inherit";

/// Write access for a job. Only delegate, which runs in its own worktree,
/// asks for any.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Write {
    /// Read-only, or the CLI's own sandbox with `inherit_sandbox`.
    #[default]
    None,
    /// Writes in the working directory only. Codex: `workspace-write`.
    /// Claude Code: `acceptEdits`, and Bash inside Claude Code's sandbox
    /// (macOS and Linux; on Windows Bash is not allowed).
    Workspace,
    /// No sandbox. Codex: `danger-full-access`. Claude Code:
    /// `bypassPermissions`.
    Full,
}

impl Write {
    /// `job.resolved.sandbox` for this mode, `None` for read-only.
    pub fn name(self) -> Option<&'static str> {
        match self {
            Write::None => None,
            Write::Workspace => Some("workspace_write"),
            Write::Full => Some("full"),
        }
    }
}

/// Whether Claude Code's Bash sandbox exists on this platform.
pub const CLAUDE_SANDBOX_AVAILABLE: bool = cfg!(any(target_os = "macos", target_os = "linux"));

/// Claude Code settings for a workspace-write run: Bash runs only inside the
/// sandbox, which allows writes in the working directory and temp only,
/// minus `protect`. The sandbox also allows a linked worktree's main `.git`,
/// so the caller's git data comes in through `protect`.
fn claude_write_settings(protect: &[PathBuf], write_root: Option<&Path>) -> String {
    let mut sandbox = serde_json::json!({
        "enabled": true,
        "autoAllowBashIfSandboxed": true,
        "allowUnsandboxedCommands": false,
        // Without it Claude Code runs Bash unsandboxed when the sandbox's
        // dependencies (bubblewrap, socat on Linux) are missing.
        "failIfUnavailable": true,
    });
    let mut filesystem = serde_json::Map::new();
    if let Some(root) = write_root {
        filesystem.insert("allowWrite".into(), serde_json::json!([root]));
    }
    if !protect.is_empty() {
        filesystem.insert("denyWrite".into(), serde_json::json!(protect));
    }
    if !filesystem.is_empty() {
        sandbox["filesystem"] = serde_json::Value::Object(filesystem);
    }
    serde_json::json!({ "sandbox": sandbox }).to_string()
}

/// Replace the value after `flag`, or append the pair.
fn set_pair(args: &mut Vec<String>, flag: &str, value: &str) {
    match args.iter().position(|a| a == flag) {
        Some(i) if i + 1 < args.len() => args[i + 1] = value.to_string(),
        _ => args.extend([flag.to_string(), value.to_string()]),
    }
}

/// The file-edit allow rule for a workspace-write Claude Code job: edits
/// under the working directory only. A bare `Edit` or `Write` rule matches
/// every path, so the file tools could write outside the worktree, into
/// the caller's tree. `Edit(...)` rules cover every file-editing tool.
const CLAUDE_EDIT_WORKSPACE: &str = "Edit(./**)";

/// The tools a workspace-write Claude Code job is shown, Bash aside. Left
/// out: subagents (`Task`), the network (`WebSearch`, `WebFetch`), and the
/// tools that schedule or start work outside the worktree that outlives
/// the job (`CronCreate`, `RemoteTrigger`, `ScheduleWakeup` and the like).
const CLAUDE_WRITE_TOOLS: &str = "Read,Grep,Glob,Edit,Write,NotebookEdit";

/// Remove a flag and its value, whatever the value.
fn drop_flag(args: &mut Vec<String>, flag: &str) {
    if let Some(i) = args.iter().position(|a| a == flag) {
        let end = (i + 2).min(args.len());
        args.drain(i..end);
    }
}

/// Give a Claude Code job write access.
fn claude_write(
    args: &mut Vec<String>,
    write: Write,
    protect: &[PathBuf],
    write_root: Option<&Path>,
    warnings: &mut Vec<String>,
) {
    // A write job lists the tools a code change needs (set below); a full
    // job keeps Claude Code's whole tool set.
    if write != Write::None {
        drop_flag(args, "--tools");
    }
    match write {
        Write::None => {}
        Write::Workspace => {
            set_pair(args, "--permission-mode", "acceptEdits");
            if CLAUDE_SANDBOX_AVAILABLE {
                // `//path` is an absolute path in a permission rule.
                let edit = match write_root {
                    Some(root) => format!("Edit(/{}/**)", root.display()),
                    None => CLAUDE_EDIT_WORKSPACE.to_string(),
                };
                set_pair(
                    args,
                    "--allowedTools",
                    &format!("Read,Grep,Glob,{edit},Bash"),
                );
                set_pair(args, "--tools", &format!("{CLAUDE_WRITE_TOOLS},Bash"));
                args.extend([
                    "--settings".to_string(),
                    claude_write_settings(protect, write_root),
                ]);
            } else {
                if write_root.is_some() {
                    warnings.push(
                        "on this platform Claude Code could edit only files under the workspace \
                         directory, not the rest of the repository"
                            .to_string(),
                    );
                }
                set_pair(
                    args,
                    "--allowedTools",
                    &format!("Read,Grep,Glob,{CLAUDE_EDIT_WORKSPACE}"),
                );
                set_pair(args, "--tools", CLAUDE_WRITE_TOOLS);
                warnings.push(
                    "Claude Code has no Bash sandbox on this platform, so Bash was not allowed: \
                     the run could edit files but not run commands or tests"
                        .to_string(),
                );
            }
        }
        Write::Full => {
            set_pair(args, "--permission-mode", "bypassPermissions");
            set_pair(
                args,
                "--allowedTools",
                "Read,Grep,Glob,Edit,MultiEdit,Write,Bash",
            );
        }
    }
}

/// Give a Codex job write access: `-s` for `exec`, `-c sandbox_mode=` for
/// `exec resume`. New options go before the last `tail` arguments (`-`,
/// and the thread ID when resuming).
fn codex_write(
    args: &mut Vec<String>,
    tail: usize,
    write: Write,
    write_root: Option<&Path>,
    tmp_dir: Option<&Path>,
) {
    let mode = match write {
        Write::None => return,
        Write::Workspace => "workspace-write",
        Write::Full => "danger-full-access",
    };
    if write == Write::Workspace {
        // `/tmp` and `$TMPDIR` hold other repositories and sessions; the
        // run gets its own temporary directory instead.
        let mut options = vec![
            "-c".to_string(),
            "sandbox_workspace_write.exclude_slash_tmp=true".to_string(),
            "-c".to_string(),
            "sandbox_workspace_write.exclude_tmpdir_env_var=true".to_string(),
        ];
        let roots: Vec<serde_json::Value> = write_root
            .into_iter()
            .chain(tmp_dir)
            .map(|p| serde_json::Value::from(p.display().to_string()))
            .collect();
        if !roots.is_empty() {
            // A TOML array of strings; JSON string escaping is valid TOML.
            options.extend([
                "-c".to_string(),
                format!(
                    "sandbox_workspace_write.writable_roots={}",
                    serde_json::Value::from(roots)
                ),
            ]);
        }
        let at = args.len().saturating_sub(tail);
        args.splice(at..at, options);
    }
    for i in 0..args.len().saturating_sub(1) {
        if args[i] == "-s" {
            args[i + 1] = mode.to_string();
        } else if args[i] == "-c" && args[i + 1].starts_with("sandbox_mode=") {
            args[i + 1] = format!("sandbox_mode=\"{mode}\"");
        }
    }
}

/// `TMPDIR` for a run that writes and has a private temporary directory.
fn tmp_env(req: &AskRequest) -> Option<(String, String)> {
    (req.write != Write::None && !req.inherit_sandbox)
        .then_some(req.tmp_dir.as_ref())
        .flatten()
        .map(|d| ("TMPDIR".to_string(), d.display().to_string()))
}

/// The sandbox recorded for a job.
fn sandbox_name(inherit: bool) -> String {
    if inherit {
        INHERIT_SANDBOX
    } else {
        ASK_SANDBOX
    }
    .to_string()
}

/// Remove each adjacent `flag value` pair from `args`.
fn drop_pairs(args: &mut Vec<String>, pairs: &[(&str, &str)]) {
    for (flag, value) in pairs {
        if let Some(i) = args
            .windows(2)
            .position(|w| w[0] == *flag && w[1] == *value)
        {
            args.drain(i..i + 2);
        }
    }
}

/// The prefix of the Codex permission profile a confined read-only job
/// runs under. Each job gets its own name, so a profile of the same name in
/// the user's or a project's config cannot add rules to it.
const CODEX_READ_PROFILE: &str = "secondo_read";

/// The first Codex version confined jobs were tested with. An older one may
/// not know permission profiles and would then fall back to the config's
/// `sandbox_mode`, so it keeps the read-only sandbox.
const CODEX_PROFILE_MIN: (u64, u64, u64) = (0, 179, 0);

/// Directories outside the workspace a confined Codex job's shell may read
/// when they exist: tool installs, so `git` and other commands run. Codex's
/// `:minimal` covers the system's own.
const CODEX_TOOL_DIRS: [&str; 4] = [
    "/Library/Developer/CommandLineTools",
    "/opt/homebrew",
    "/usr/local",
    "/nix",
];

/// Shared temporary directories, which hold other sessions' files: denied
/// unless a more specific entry (the workspace, a job file) allows a path.
/// Codex's macOS sandbox also opens `/private/var/tmp` as scratch space
/// unless denied.
const CODEX_TMP_DIRS: [&str; 4] = ["/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp"];

/// Whether granting `dir` would open the home directory or the whole disk.
fn too_broad(dir: &Path, home: Option<&Path>) -> bool {
    dir.parent().is_none() || home.is_some_and(|h| h.starts_with(dir))
}

/// The directories a confined Codex job must read to start: Codex's sandbox
/// helper runs `program` again, so the directory of each link on the way to
/// the binary, and the binary's own, must be readable. When `program` is
/// reached through a link, the install directory above the binary is too
/// (a release's `bin/codex`, or an npm package's `bin/codex.js` beside its
/// vendored binaries). Never the home directory, an ancestor of it, or `/`.
fn codex_program_dirs(program: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut cur = program.to_path_buf();
    for _ in 0..16 {
        // Each symlink on the path, its own and its parents'.
        let mut at = PathBuf::new();
        for c in cur.components() {
            at.push(c);
            if at
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
                && let Some(parent) = at.parent()
            {
                dirs.push(parent.to_path_buf());
            }
        }
        if let Some(parent) = cur.parent() {
            dirs.push(parent.to_path_buf());
        }
        match std::fs::read_link(&cur) {
            Ok(target) => {
                cur = match cur.parent() {
                    Some(parent) if target.is_relative() => parent.join(target),
                    _ => target,
                }
            }
            Err(_) => break,
        }
    }
    if let Ok(real) = std::fs::canonicalize(program)
        && let Some(parent) = real.parent()
    {
        dirs.push(parent.to_path_buf());
        if std::fs::canonicalize(program.parent().unwrap_or(program))
            .ok()
            .as_deref()
            != Some(parent)
            && let Some(install) = parent.parent()
        {
            dirs.push(install.to_path_buf());
        }
    }

    // A link to the home directory is as broad as the home directory.
    dirs.retain(|d| {
        !too_broad(d, home) && !std::fs::canonicalize(d).is_ok_and(|real| too_broad(&real, home))
    });
    dirs.sort();
    dirs.dedup();
    dirs
}

/// Characters Codex reads as a glob in a permission path.
fn has_glob(path: &str) -> bool {
    path.contains(['*', '?', '[', ']', '{', '}'])
}

/// `-c` options that run a read-only Codex job under a permission profile
/// that reads only `workspace`, `files` (the diff, the paths a challenge
/// names, the git directory) and what commands need, instead of the
/// read-only sandbox, which reads the whole disk (#378). Codex applies a
/// profile only without `-s`/`sandbox_mode`, which the caller removes.
/// Also returns warnings for paths that could not be granted.
fn codex_read_profile(
    program: &Path,
    workspace: &Path,
    files: &[PathBuf],
    home: Option<&Path>,
) -> (Vec<String>, Vec<String>) {
    let real_workspace = std::fs::canonicalize(workspace).unwrap_or(workspace.to_path_buf());
    let mut warnings = Vec::new();
    // One entry per path; a read grant wins over a shared-temp deny.
    let mut entries: std::collections::BTreeMap<String, &str> = Default::default();
    for dir in CODEX_TMP_DIRS {
        if Path::new(dir).exists() {
            entries.insert(dir.into(), "deny");
        }
    }
    // A named path is granted as its real path (`../x` is outside the
    // workspace), unless the workspace grant covers it.
    // The caller's spelling is granted too when it is a link, so the path
    // the prompt names exists in Linux's sandbox, which mounts what it grants.
    let named = files
        .iter()
        .filter_map(|f| std::fs::canonicalize(f).ok().map(|real| (f, real)))
        .filter(|(_, real)| !real.starts_with(&real_workspace))
        .flat_map(|(f, real)| {
            let plain = f.is_absolute()
                && !f
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir));
            let spelled = (plain && f.as_path() != real).then(|| f.clone());
            std::iter::once(real).chain(spelled)
        });
    let reads = CODEX_TOOL_DIRS
        .iter()
        .map(PathBuf::from)
        .filter(|d| d.exists())
        .chain(codex_program_dirs(program, home))
        .chain(named)
        .chain(std::iter::once(real_workspace.clone()));
    for path in reads {
        let path = path.display().to_string();
        if has_glob(&path) {
            warnings.push(format!(
                "Codex cannot be given read access to `{path}`, whose name it would read as a pattern"
            ));
            continue;
        }
        // A shared temp directory itself stays denied: on macOS Codex makes
        // it writable scratch space when it is not.
        if CODEX_TMP_DIRS.contains(&path.as_str()) {
            warnings.push(format!(
                "Codex was not given read access to `{path}`, a shared temporary directory"
            ));
            continue;
        }
        entries.insert(path, "read");
    }
    // Linux's sandbox masks a denied directory even under a more specific
    // read grant, so a shared temp directory holding a granted path is left
    // to the allowlist there instead of denied.
    if cfg!(target_os = "linux") {
        let granted: Vec<String> = entries
            .iter()
            .filter(|(_, a)| **a == "read")
            .map(|(p, _)| p.clone())
            .collect();
        entries.retain(|dir, access| {
            *access != "deny"
                || !granted
                    .iter()
                    .any(|g| Path::new(g).starts_with(dir.as_str()))
        });
    }
    let mut table = vec![r#"":minimal"="read""#.to_string()];
    table.extend(
        entries
            .iter()
            .map(|(path, access)| format!("{}={}", toml_string(path), toml_string(access))),
    );
    // The workspace is granted by its path, not as `:workspace_roots`, which
    // a resumed session restores from the earlier run.
    let name = codex_profile_name();
    let args = vec![
        "-c".into(),
        format!("default_permissions={}", toml_string(&name)),
        "-c".into(),
        format!("permissions.{name}.filesystem={{{}}}", table.join(", ")),
    ];
    (args, warnings)
}

/// A profile name no config defines: [`CODEX_READ_PROFILE`] and a suffix
/// unique to this process and moment.
fn codex_profile_name() -> String {
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!(
        "{CODEX_READ_PROFILE}_{:x}_{nanos:x}_{n:x}",
        std::process::id()
    )
}

/// `git_dir` and the object stores it borrows from (`objects/info/alternates`,
/// as `git clone --shared` or `--reference` writes), which a confined job's
/// git must read too.
pub fn git_dir_reads(git_dir: &Path) -> Vec<PathBuf> {
    let objects = git_dir.join("objects");
    let mut dirs = vec![git_dir.to_path_buf()];
    if let Ok(text) = std::fs::read_to_string(objects.join("info/alternates")) {
        dirs.extend(
            text.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .filter_map(|l| std::fs::canonicalize(objects.join(l)).ok()),
        );
    }
    dirs
}

/// Files that hold managed Codex requirements, which can replace the
/// generated permission profile.
const CODEX_MANAGED_FILES: [&str; 3] = [
    "/etc/codex/requirements.toml",
    "/etc/codex/managed_config.toml",
    "/Library/Managed Preferences/com.openai.codex.plist",
];

/// Why a read-only Codex job cannot run confined, `None` when it can.
fn codex_not_confinable(profile: Option<&str>, version: Option<&str>) -> Option<String> {
    if cfg!(windows) {
        return Some("on Windows".into());
    }
    if profile.is_some() {
        // A config profile may set its own `sandbox_mode`, which turns
        // permission profiles off.
        return Some("with `profile`".into());
    }
    // macOS also manages preferences per user.
    let user_prefs = std::env::var("USER")
        .ok()
        .map(|u| format!("/Library/Managed Preferences/{u}/com.openai.codex.plist"));
    if let Some(file) = CODEX_MANAGED_FILES
        .iter()
        .map(|f| f.to_string())
        .chain(user_prefs)
        .find(|f| Path::new(f).exists())
    {
        // Managed requirements can replace a profile they do not list with
        // their own default.
        return Some(format!("with Codex requirements managed in `{file}`"));
    }
    let (a, b, c) = CODEX_PROFILE_MIN;
    match version.and_then(crate::probe::parse_triple) {
        Some(v) if v >= CODEX_PROFILE_MIN => None,
        Some(_) => Some(format!("with a Codex older than {a}.{b}.{c}")),
        None => Some("when the Codex version cannot be read".into()),
    }
}

/// Run a read-only Codex job confined (replacing the read-only sandbox
/// flags in `args` before the last `tail` arguments), or warn why not.
/// Returns whether it is confined.
#[allow(clippy::too_many_arguments)]
fn codex_confine(
    args: &mut Vec<String>,
    tail: usize,
    program: &Path,
    workspace: &Path,
    files: &[PathBuf],
    profile: Option<&str>,
    version: Option<&str>,
    warnings: &mut Vec<String>,
) -> bool {
    if let Some(why) = codex_not_confinable(profile, version) {
        warnings.push(format!(
            "Codex's read-only sandbox can read the whole disk, and {why} this job is not \
             confined to the repository"
        ));
        return false;
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .and_then(|h| std::fs::canonicalize(&h).ok().or(Some(h)));
    let (options, more) = codex_read_profile(program, workspace, files, home.as_deref());
    warnings.extend(more);
    drop_pairs(args, &CODEX_READ_ONLY);
    let at = args.len().saturating_sub(tail);
    args.splice(at..at, options);
    true
}

/// git in a confined Codex job reads no user config or global ignore file,
/// which are outside what the job may read.
const CODEX_CONFINED_ENV: [(&str, &str); 4] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_COUNT", "1"),
    ("GIT_CONFIG_KEY_0", "core.excludesFile"),
    ("GIT_CONFIG_VALUE_0", "/dev/null"),
];

/// [`CODEX_CONFINED_ENV`] when `confined`.
fn codex_confined_env(confined: bool) -> Vec<(String, String)> {
    CODEX_CONFINED_ENV
        .iter()
        .filter(|_| confined)
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The flags that force read-only, for `inherit`.
const CODEX_READ_ONLY: [(&str, &str); 2] =
    [("-s", "read-only"), ("-c", r#"sandbox_mode="read-only""#)];
const CLAUDE_READ_ONLY: [(&str, &str); 3] = [
    ("--permission-mode", "dontAsk"),
    ("--allowedTools", "Read,Grep,Glob"),
    CLAUDE_READ_ONLY_TOOLS,
];

/// The tools a read-only Claude Code job is shown. `--allowedTools` alone
/// still sends every built-in tool's definition and the skill listing,
/// about 34k tokens on every turn, for tools that are then denied.
const CLAUDE_READ_ONLY_TOOLS: (&str, &str) = ("--tools", "Read,Grep,Glob");

/// Put before a read-only Claude Code prompt, so the model does not spend a
/// turn on a shell it does not have and report the denial as a result.
const CLAUDE_READ_ONLY_NOTE: &str = "You have the Read, Grep and Glob tools only: there is no \
     shell, so do not try to run commands (git included); read files instead. If you are asked \
     to run something, say that you did not run it and that any result comes from reading the \
     files, never present it as command output. Otherwise do not mention the missing shell.\n\n";

/// The MCP server name a review's git reads are served under: its tools
/// are `mcp__secondo_git__log`, `__show`, `__blame` and `__diff`.
const GIT_READS_SERVER: &str = "secondo_git";

/// Put before a review prompt that has the git-read tools.
const CLAUDE_GIT_READS_NOTE: &str = "Your tools are the secondo_git tools: read, grep and \
     glob, which read the files under review (your working directory, and any diff file or \
     path the prompt names), and log, show, blame and diff, which read the repository's \
     committed history. They are the only way to read files: there are no other file tools \
     and no shell, so do not try to run tests or builds, and do not try to read anything \
     else.\n\n";

/// Claude Code's built-in file tools, which a review does not get: they
/// read any file the user can, and a user's allow rules would widen any
/// path rule secondo set (issue 363).
const CLAUDE_FILE_TOOLS: &str = "Read,Grep,Glob";

/// A review's git and file reads, served by secondo (issues 153 and 363).
#[derive(Debug, Clone)]
pub struct GitReads {
    /// The secondo binary, run as `secondo git-reads`.
    pub program: PathBuf,
    /// Files outside the snapshot its `read` may open: the review's diff.
    pub files: Vec<PathBuf>,
    /// The repository's git directory when it is outside the working
    /// directory (a snapshot is a linked worktree): a confined Codex job
    /// reads it so its own `git` commands work.
    pub git_dir: Option<PathBuf>,
}

/// `--mcp-config` for a review with git reads: only secondo's git server.
fn git_reads_mcp_config(reads: &GitReads, root: &Path) -> String {
    let mut args = vec![
        "git-reads".to_string(),
        "--root".to_string(),
        root.display().to_string(),
    ];
    for f in &reads.files {
        args.extend(["--file".to_string(), f.display().to_string()]);
    }
    serde_json::json!({
        "mcpServers": {
            GIT_READS_SERVER: {
                "command": reads.program,
                "args": args,
            }
        }
    })
    .to_string()
}

/// An ask job to build.
#[derive(Debug, Clone)]
pub struct AskRequest {
    /// A read-only review in a snapshot: secondo serves Claude Code its
    /// file reads (`read`, `grep`, `glob`, confined to the snapshot and the
    /// diff) and git reads (`log`, `show`, `blame`, `diff`), in place of
    /// the built-in file tools.
    pub git_reads: Option<GitReads>,
    /// Paths a write job must not change, for example the caller's git
    /// data when the workspace is a linked worktree. Claude Code: denied
    /// to sandboxed Bash.
    pub protect: Vec<PathBuf>,
    /// Where a write job may write when that is wider than `workspace`:
    /// the worktree root when the workspace is a subdirectory of it.
    pub write_root: Option<PathBuf>,
    /// A private temporary directory for a Codex run that writes: `TMPDIR`
    /// points at it, and it replaces `/tmp` and `$TMPDIR`, which Codex's
    /// `workspace-write` otherwise makes writable.
    pub tmp_dir: Option<PathBuf>,
    /// Which backend.
    pub backend: BackendKind,
    /// The resolved executable.
    pub program: PathBuf,
    /// The workspace, absolute.
    pub workspace: PathBuf,
    /// The whole prompt, sent on stdin.
    pub prompt: String,
    /// Passed to the CLI as given.
    pub model: Option<String>,
    /// Passed to the CLI as given.
    pub effort: Option<String>,
    /// Codex profile, passed as given. Claude Code has no profiles.
    pub profile: Option<String>,
    /// `CODEX_HOME` to read Codex's config from; `None` uses the process
    /// environment.
    pub codex_home: Option<PathBuf>,
    /// The CLI version, when probed.
    pub cli_version: Option<String>,
    /// Ask for structured output (review, challenge). `None` for ask.
    pub structured: Option<Structured>,
    /// Keep the backend session so it can be resumed. Off for reviews.
    pub persist_session: bool,
    /// Resume this backend session (Claude Code session ID or Codex thread
    /// ID) instead of starting a new one.
    pub resume: Option<String>,
    /// Warnings to return with the result.
    pub warnings: Vec<String>,
    /// Appended to the CLI arguments as given.
    pub extra_args: Vec<String>,
    /// Leave the sandbox and permissions to the CLI's own config instead of
    /// forcing read-only.
    pub inherit_sandbox: bool,
    /// Write access; only delegate sets it.
    pub write: Write,
}

/// Structured output settings for review and challenge.
#[derive(Debug, Clone)]
pub struct Structured {
    /// The JSON Schema the result must match.
    pub schema: Value,
    /// Where to write the schema for Codex's `--output-schema`.
    pub schema_file: PathBuf,
    /// An extra directory the backend must be able to read, such as the job
    /// directory with the diff.
    pub read_dir: Option<PathBuf>,
    /// Keep at most this many findings.
    pub max_findings: Option<usize>,
    /// Merged into the result, such as `coverage`.
    pub extra: Map<String, Value>,
    /// Where the files the findings name are, to check their line ranges.
    pub check_root: Option<PathBuf>,
    /// Earlier dismissals: matching findings move to `dismissed`.
    pub dismissals: Vec<Value>,
}

/// How a parser turns the final output into a result.
#[derive(Debug, Clone)]
pub(crate) enum Shape {
    Answer,
    Findings {
        max_findings: Option<usize>,
        extra: Map<String, Value>,
        check_root: Option<PathBuf>,
        dismissals: Vec<Value>,
    },
    /// `codex exec review` prose, with paths relative to `root`.
    NativeReview {
        roots: Vec<String>,
        max_findings: Option<usize>,
        extra: Map<String, Value>,
        check_root: Option<PathBuf>,
        dismissals: Vec<Value>,
    },
}

impl Shape {
    fn from_request(structured: Option<&Structured>) -> Shape {
        match structured {
            None => Shape::Answer,
            Some(s) => Shape::Findings {
                max_findings: s.max_findings,
                extra: s.extra.clone(),
                check_root: s.check_root.clone(),
                dismissals: s.dismissals.clone(),
            },
        }
    }

    /// The result from the final text, or from a structured object when the
    /// backend gave one. Text that should be JSON and is not is returned as
    /// `raw` with a warning.
    fn result(
        &self,
        text: String,
        structured: Option<Value>,
    ) -> (Option<Value>, Option<String>, Vec<String>) {
        match self {
            Shape::Answer => (Some(ask_result(text)), None, Vec::new()),
            Shape::Findings {
                max_findings,
                extra,
                check_root,
                dismissals,
            } => {
                let (value, text) = match structured {
                    Some(value) if is_findings_reply(&value) => (Some(value), text),
                    Some(value) if text.trim().is_empty() => (None, value.to_string()),
                    _ => (parse_json_text(&text).filter(is_findings_reply), text),
                };
                match value {
                    Some(value) => {
                        let (mut value, mut warnings) =
                            findings::normalize(value, *max_findings, extra, dismissals);
                        if let Some(root) = check_root {
                            warnings.extend(findings::check_lines(&mut value, root));
                        }
                        (Some(value), None, warnings)
                    }
                    _ => (
                        extra_only(extra),
                        Some(text),
                        vec!["output_unparseable".to_string()],
                    ),
                }
            }
            Shape::NativeReview {
                roots,
                max_findings,
                extra,
                check_root,
                dismissals,
            } => match findings::parse_native_review(&text, roots) {
                Some(value) => {
                    let (mut value, mut warnings) =
                        findings::normalize(value, *max_findings, extra, dismissals);
                    if let Some(root) = check_root {
                        warnings.extend(findings::check_lines(&mut value, root));
                    }
                    (Some(value), None, warnings)
                }
                None => (
                    extra_only(extra),
                    Some(text),
                    vec!["output_unparseable".to_string()],
                ),
            },
        }
    }
}

impl Shape {
    /// What secondo knows whatever the backend printed, for a result that
    /// does not parse.
    fn known(&self) -> Option<Value> {
        match self {
            Shape::Answer => None,
            Shape::Findings { extra, .. } | Shape::NativeReview { extra, .. } => extra_only(extra),
        }
    }
}

/// What secondo knows whatever the backend printed (coverage, reviewer),
/// kept beside `raw` when the output does not parse.
fn extra_only(extra: &Map<String, Value>) -> Option<Value> {
    (!extra.is_empty()).then(|| Value::Object(extra.clone()))
}

/// Where `codex exec review` looks.
#[derive(Debug, Clone)]
pub enum NativeTarget {
    /// The changes a commit introduces.
    Commit(String),
    /// `HEAD` against a base commit.
    Base(String),
}

/// A Codex native review to build.
#[derive(Debug, Clone)]
pub struct NativeReviewRequest {
    /// The codex executable.
    pub program: PathBuf,
    /// The snapshot worktree, checked out at the reviewed commit.
    pub worktree: PathBuf,
    /// What to review.
    pub target: NativeTarget,
    /// Passed as given.
    pub model: Option<String>,
    /// Passed as `-c model_reasoning_effort=`.
    pub effort: Option<String>,
    /// Passed as `-c profile=`; `codex exec review` has no `-p`.
    pub profile: Option<String>,
    /// `CODEX_HOME`; `None` uses the process environment.
    pub codex_home: Option<PathBuf>,
    /// Keep at most this many findings.
    pub max_findings: Option<usize>,
    /// Merged into the result, such as `coverage`.
    pub extra: Map<String, Value>,
    /// Earlier dismissals: matching findings move to `dismissed`.
    pub dismissals: Vec<Value>,
    /// Warnings to return with the result.
    pub warnings: Vec<String>,
    /// Appended to the CLI arguments as given.
    pub extra_args: Vec<String>,
    /// Leave the sandbox to Codex's own config instead of forcing read-only.
    pub inherit_sandbox: bool,
    /// The CLI's version, which decides whether the job can be confined.
    pub cli_version: Option<String>,
}

/// Build a native review job on `backend`, `None` when it has no built-in
/// reviewer. A thin wrapper over [`crate::Backend::native_review`].
pub fn native_review_job(backend: BackendKind, req: NativeReviewRequest) -> Option<AskJob> {
    crate::backend(backend).native_review(req)
}

/// A `codex exec review` job. It takes no prompt and no output schema
/// (codex-cli 0.177.4 rejects `--output-schema` here and a prompt together
/// with `--commit` or `--base`), so the prose result is parsed.
pub(crate) fn codex_native_review(req: NativeReviewRequest) -> AskJob {
    let mut warnings = req.warnings.clone();
    warnings
        .push("native review: Codex reports no confidence and no recommendation field".to_string());
    let secondo_entries = codex_secondo_entries(req.codex_home.as_deref());
    let mut args: Vec<String> = vec![
        "exec".into(),
        "review".into(),
        "--json".into(),
        "--ephemeral".into(),
        "--skip-git-repo-check".into(),
        "-c".into(),
        r#"sandbox_mode="read-only""#.into(),
    ];
    if let Some(model) = &req.model {
        args.extend(["-m".into(), model.clone()]);
    }
    if let Some(profile) = &req.profile {
        args.extend(["-c".into(), format!("profile={}", toml_string(profile))]);
    }
    if let Some(effort) = &req.effort {
        args.extend([
            "-c".into(),
            format!("model_reasoning_effort={}", toml_string(effort)),
        ]);
    }
    for name in &secondo_entries {
        args.extend(["-c".into(), format!("mcp_servers.{name}.enabled=false")]);
    }
    args.extend(req.extra_args.iter().cloned());
    match &req.target {
        NativeTarget::Commit(sha) => args.extend(["--commit".into(), sha.clone()]),
        NativeTarget::Base(sha) => args.extend(["--base".into(), sha.clone()]),
    }
    if req.inherit_sandbox {
        drop_pairs(&mut args, &CODEX_READ_ONLY);
    }
    // The snapshot is a linked worktree: its git data is in the
    // repository's own git directory.
    let confined = !req.inherit_sandbox && {
        let git_dir: Vec<PathBuf> = secondo_core::git::common_dir(&req.worktree)
            .map(|d| git_dir_reads(&d))
            .unwrap_or_default();
        codex_confine(
            &mut args,
            0,
            &req.program,
            &req.worktree,
            &git_dir,
            req.profile.as_deref(),
            req.cli_version.as_deref(),
            &mut warnings,
        )
    };
    let resolved = Resolved {
        model: req.model.clone(),
        effort: req.effort.clone(),
        profile: req.profile.clone(),
        sandbox: sandbox_name(req.inherit_sandbox),
        cli_version: None,
        ..Resolved::default()
    };
    // Codex may print the worktree path as given or resolved (on macOS,
    // /var is /private/var), so both are stripped.
    let mut roots = vec![req.worktree.display().to_string()];
    if let Ok(real) = std::fs::canonicalize(&req.worktree) {
        let real = real.display().to_string();
        let real = real
            .strip_prefix(r"\\?\")
            .map(str::to_string)
            .unwrap_or(real);
        if !roots.contains(&real) {
            roots.push(real);
        }
    }
    let shape = Shape::NativeReview {
        roots,
        max_findings: req.max_findings,
        extra: req.extra,
        check_root: Some(req.worktree.clone()),
        dismissals: req.dismissals,
    };
    AskJob {
        spec: ProcessSpec {
            program: req.program,
            args,
            env: req
                .codex_home
                .iter()
                .map(|h| ("CODEX_HOME".to_string(), h.display().to_string()))
                .chain(codex_confined_env(confined))
                .collect(),
            cwd: req.worktree,
            stdin: None,
        },
        parser: Box::new(NoSession(Box::new(CodexParser::new(warnings, shape)))),
        resolved,
    }
}

/// A TOML basic string, for `-c key=value` overrides.
fn toml_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Forwards to a parser but reports no session: for runs whose session the
/// CLI does not keep (`--no-session-persistence`, `--ephemeral`), so a job
/// never offers a resume that cannot work.
struct NoSession(Box<dyn OutputParser>);

impl OutputParser for NoSession {
    fn line(&mut self, line: &str) -> Option<String> {
        self.0.line(line)
    }

    fn session(&self) -> Option<secondo_core::SessionInfo> {
        None
    }

    fn complete(&self) -> bool {
        self.0.complete()
    }

    fn finish(self: Box<Self>, exit: &Exit) -> Parsed {
        let mut parsed = self.0.finish(exit);
        parsed.session = None;
        parsed
    }
}

fn keep_session_if(persist: bool, parser: Box<dyn OutputParser>) -> Box<dyn OutputParser> {
    if persist {
        parser
    } else {
        Box::new(NoSession(parser))
    }
}

fn is_findings_reply(value: &Value) -> bool {
    matches!(
        value["verdict"].as_str(),
        Some("approve" | "needs_attention" | "block")
    ) && value["findings"]
        .as_array()
        .is_some_and(|findings| findings.iter().all(Value::is_object))
}

/// JSON from a final message, allowing a fenced code block around it.
fn parse_json_text(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    let inner = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))?
        .strip_suffix("```")?;
    serde_json::from_str(inner.trim()).ok()
}

/// The process, its parser, and what the job will use.
pub struct AskJob {
    /// The process to run.
    pub spec: ProcessSpec,
    /// The parser for its stdout.
    pub parser: Box<dyn OutputParser>,
    /// Model, effort, profile and sandbox as requested.
    pub resolved: Resolved,
}

/// The most bytes in a backend session ID.
const MAX_SESSION_ID_BYTES: usize = 128;

/// Whether `id` can be a backend session ID to resume: ASCII letters,
/// digits, `-` and `_`, starting with a letter or digit, at most 128
/// bytes long. Both CLIs emit UUIDs today. The ID goes
/// into the backend's arguments, where one that starts with `-` would be
/// read as an option, so anything else is refused before a job is made
/// (#588).
pub fn valid_session_id(id: &str) -> bool {
    id.len() <= MAX_SESSION_ID_BYTES
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Build an ask job: a new session, or a resumed one when `req.resume` is
/// set. A thin wrapper over [`crate::Backend`].
pub fn ask_job(req: AskRequest) -> AskJob {
    let backend = crate::backend(req.backend);
    match req.resume.clone() {
        Some(session) => backend.resume(req, &session),
        None => backend.start(req),
    }
}

/// What every ask job starts from: the resolved settings, the result shape
/// and the warnings so far.
fn common(req: &AskRequest) -> (Resolved, Shape, Vec<String>) {
    let resolved = Resolved {
        model: req.model.clone(),
        effort: req.effort.clone(),
        profile: req.profile.clone(),
        sandbox: req
            .write
            .name()
            .map(str::to_string)
            .unwrap_or_else(|| sandbox_name(req.inherit_sandbox)),
        cli_version: req.cli_version.clone(),
        ..Resolved::default()
    };
    (
        resolved,
        Shape::from_request(req.structured.as_ref()),
        req.warnings.clone(),
    )
}

/// A Claude Code ask job; `req.resume` picks a session to resume.
pub(crate) fn claude_job(req: AskRequest) -> AskJob {
    let (resolved, shape, mut warnings) = common(&req);
    let session_id = req
        .resume
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if req.profile.is_some() {
        warnings.push("Claude Code has no profiles; `profile` was ignored".to_string());
    }
    let mut args = claude_ask_args(&session_id, req.model.as_deref(), req.effort.as_deref());
    // The session in the same argument as its flag: `--resume` takes an
    // optional value, so a separate one that began with `-` would be read
    // as an option of its own (#588).
    if req.resume.is_some()
        && let Some(at) = args.iter().position(|a| a == "--session-id")
    {
        args.splice(at..at + 2, [format!("--resume={session_id}")]);
    }
    let git_reads = req
        .git_reads
        .as_ref()
        .filter(|_| req.write == Write::None && !req.inherit_sandbox);
    if let Some(s) = &req.structured {
        args.extend(["--json-schema".to_string(), s.schema.to_string()]);
        // With secondo's reads, the diff is opened through them.
        if let Some(dir) = s.read_dir.as_ref().filter(|_| git_reads.is_none()) {
            args.extend(["--add-dir".to_string(), dir.display().to_string()]);
        }
    }
    if !req.persist_session {
        args.push("--no-session-persistence".to_string());
    }
    if let Some(reads) = git_reads {
        set_pair(
            &mut args,
            "--mcp-config",
            &git_reads_mcp_config(reads, &req.workspace),
        );
        set_pair(
            &mut args,
            "--allowedTools",
            &format!("mcp__{GIT_READS_SERVER}"),
        );
        // No built-in tools, and the file tools denied outright, which a
        // user's allow rules cannot undo.
        set_pair(&mut args, CLAUDE_READ_ONLY_TOOLS.0, "");
        args.extend([
            "--disallowedTools".to_string(),
            CLAUDE_FILE_TOOLS.to_string(),
        ]);
        // The snapshot's own settings (its hooks above all) are not loaded:
        // they come from the code under review.
        args.extend(["--setting-sources".to_string(), "user".to_string()]);
    }
    let git_reads = git_reads.is_some();
    if req.inherit_sandbox {
        drop_pairs(&mut args, &CLAUDE_READ_ONLY);
    } else {
        claude_write(
            &mut args,
            req.write,
            &req.protect,
            req.write_root.as_deref(),
            &mut warnings,
        );
    }
    // Extra arguments that change the tools or the permission mode make
    // the note untrue, so it is left out, and they would be undone by
    // secondo's narrowed tool list, so that goes too.
    let tools_changed = req.extra_args.iter().any(|a| {
        let flag = a.split('=').next().unwrap_or(a);
        matches!(
            flag,
            "--allowedTools"
                | "--allowed-tools"
                | "--tools"
                | "--permission-mode"
                | "--dangerously-skip-permissions"
        )
    });
    if tools_changed {
        drop_flag(&mut args, "--tools");
    }
    args.extend(req.extra_args.iter().cloned());
    let read_only = req.write == Write::None && !req.inherit_sandbox && !tools_changed;
    let prompt = if read_only && git_reads {
        format!("{CLAUDE_GIT_READS_NOTE}{}", req.prompt)
    } else if read_only {
        format!("{CLAUDE_READ_ONLY_NOTE}{}", req.prompt)
    } else if req.resume.is_some() && req.write == Write::None {
        // An earlier read-only turn of the session may have said there is
        // no shell. (Write jobs never had the note.)
        format!(
            "The earlier limit to the Read, Grep and Glob tools no longer applies.\n\n{}",
            req.prompt
        )
    } else {
        req.prompt
    };
    AskJob {
        spec: ProcessSpec {
            program: req.program.clone(),
            args,
            // Claude Code sets its own TMPDIR inside its sandbox, which
            // allows `/tmp/claude-<uid>`; see docs/delegate.md.
            env: Vec::new(),
            cwd: req.workspace.clone(),
            stdin: Some(prompt),
        },
        parser: keep_session_if(
            req.persist_session,
            Box::new(ClaudeParser {
                resumed: req.resume.is_some(),
                ..ClaudeParser::new(Some(session_id), warnings, shape)
            }),
        ),
        resolved,
    }
}

/// A Codex ask job; `req.resume` picks a thread to resume.
pub(crate) fn codex_job(req: AskRequest) -> AskJob {
    let (resolved, shape, mut warnings) = common(&req);
    let secondo_entries = codex_secondo_entries(req.codex_home.as_deref());
    let mut args = match &req.resume {
        Some(id) => codex_resume_args(
            id,
            req.model.as_deref(),
            req.effort.as_deref(),
            req.profile.as_deref(),
            &secondo_entries,
        ),
        None => codex_ask_args(
            &req.workspace,
            req.model.as_deref(),
            req.effort.as_deref(),
            req.profile.as_deref(),
            &secondo_entries,
        ),
    };
    // Options go before the trailing `-` (and, when resuming, before
    // the thread ID).
    let tail = if req.resume.is_some() { 2 } else { 1 };
    if let Some(s) = &req.structured {
        match std::fs::write(&s.schema_file, s.schema.to_string()) {
            Ok(()) => {
                let at = args.len() - tail;
                args.splice(
                    at..at,
                    [
                        "--output-schema".to_string(),
                        s.schema_file.display().to_string(),
                    ],
                );
            }
            Err(e) => warnings.push(format!(
                "could not write the output schema, so the result may not be structured: {e}"
            )),
        }
    }
    if !req.persist_session {
        let at = args.len() - tail;
        args.insert(at, "--ephemeral".to_string());
    }
    // A review or challenge (given secondo's reads) runs confined.
    let confinable = req
        .git_reads
        .as_ref()
        .filter(|_| req.write == Write::None && !req.inherit_sandbox);
    let mut confined = false;
    if req.inherit_sandbox {
        drop_pairs(&mut args, &CODEX_READ_ONLY);
    } else if let Some(reads) = confinable {
        let files: Vec<PathBuf> = reads
            .files
            .iter()
            .cloned()
            .chain(reads.git_dir.iter().flat_map(|d| git_dir_reads(d)))
            .collect();
        confined = codex_confine(
            &mut args,
            tail,
            &req.program,
            &req.workspace,
            &files,
            req.profile.as_deref(),
            req.cli_version.as_deref(),
            &mut warnings,
        );
    } else {
        codex_write(
            &mut args,
            tail,
            req.write,
            req.write_root.as_deref(),
            req.tmp_dir.as_deref(),
        );
    }
    let confined_env = codex_confined_env(confined);
    let at = args.len() - tail;
    args.splice(at..at, req.extra_args.iter().cloned());
    AskJob {
        spec: ProcessSpec {
            program: req.program.clone(),
            args,
            env: req
                .codex_home
                .iter()
                .map(|h| ("CODEX_HOME".to_string(), h.display().to_string()))
                .chain(tmp_env(&req))
                .chain(confined_env)
                .collect(),
            cwd: req.workspace.clone(),
            stdin: Some(req.prompt),
        },
        parser: keep_session_if(
            req.persist_session,
            Box::new(CodexParser::new(warnings, shape)),
        ),
        resolved,
    }
}

/// Claude Code in print mode, read-only: Read, Grep and Glob only (under
/// `dontAsk`, Bash is denied, even `ls` and `git status`), no MCP servers,
/// so no secondo inside the child. Not `--bare`: it ignores subscription logins.
pub(crate) fn claude_ask_args(
    session_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = [
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        "--session-id",
        session_id,
        "--permission-mode",
        "dontAsk",
        "--allowedTools",
        "Read,Grep,Glob",
        CLAUDE_READ_ONLY_TOOLS.0,
        CLAUDE_READ_ONLY_TOOLS.1,
        "--mcp-config",
        r#"{"mcpServers":{}}"#,
        "--strict-mcp-config",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    if let Some(model) = model {
        args.extend(["--model".to_string(), model.to_string()]);
    }
    if let Some(effort) = effort {
        args.extend(["--effort".to_string(), effort.to_string()]);
    }
    args
}

/// `codex exec` reading the prompt from stdin, in the read-only sandbox.
pub(crate) fn codex_ask_args(
    workspace: &Path,
    model: Option<&str>,
    effort: Option<&str>,
    profile: Option<&str>,
    secondo_entries: &[String],
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "exec".into(),
        "--json".into(),
        "-C".into(),
        workspace.display().to_string(),
        "-s".into(),
        "read-only".into(),
        "--skip-git-repo-check".into(),
    ];
    if let Some(model) = model {
        args.extend(["-m".into(), model.into()]);
    }
    if let Some(profile) = profile {
        args.extend(["-p".into(), profile.into()]);
    }
    if let Some(effort) = effort {
        args.extend([
            "-c".into(),
            format!("model_reasoning_effort={}", toml_string(effort)),
        ]);
    }
    for name in secondo_entries {
        args.extend(["-c".into(), format!("mcp_servers.{name}.enabled=false")]);
    }
    args.push("-".into());
    args
}

/// `codex exec resume`, which takes no `-C`, `-s` or `-p`: the process cwd
/// is the workspace, and sandbox, profile and effort go through `-c`.
pub(crate) fn codex_resume_args(
    thread_id: &str,
    model: Option<&str>,
    effort: Option<&str>,
    profile: Option<&str>,
    secondo_entries: &[String],
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "exec".into(),
        "resume".into(),
        "--json".into(),
        "--skip-git-repo-check".into(),
        "-c".into(),
        r#"sandbox_mode="read-only""#.into(),
    ];
    if let Some(model) = model {
        args.extend(["-m".into(), model.into()]);
    }
    if let Some(profile) = profile {
        args.extend(["-c".into(), format!("profile={}", toml_string(profile))]);
    }
    if let Some(effort) = effort {
        args.extend([
            "-c".into(),
            format!("model_reasoning_effort={}", toml_string(effort)),
        ]);
    }
    for name in secondo_entries {
        args.extend(["-c".into(), format!("mcp_servers.{name}.enabled=false")]);
    }
    args.push(thread_id.into());
    args.push("-".into());
    args
}

/// Names of MCP entries in Codex's `config.toml` that run secondo. Codex
/// rejects `-c mcp_servers.<name>.enabled=false` for a name that is not
/// configured, so only entries that exist are turned off.
pub(crate) fn codex_secondo_entries(codex_home: Option<&Path>) -> Vec<String> {
    let home = codex_home.map(Path::to_path_buf).or_else(|| {
        std::env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| secondo_core::home_dir().map(|h| h.join(".codex")))
    });
    let Some(home) = home else {
        return Vec::new();
    };
    match std::fs::read_to_string(home.join("config.toml")) {
        Ok(text) => secondo_entries_in(&text),
        Err(_) => Vec::new(),
    }
}

pub(crate) fn secondo_entries_in(config: &str) -> Vec<String> {
    let Ok(value) = config.parse::<toml::Table>() else {
        return Vec::new();
    };
    let Some(servers) = value.get("mcp_servers").and_then(|v| v.as_table()) else {
        return Vec::new();
    };
    servers
        .iter()
        .filter(|(_, entry)| {
            entry
                .get("command")
                .and_then(|c| c.as_str())
                .is_some_and(runs_secondo)
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Whether a command names the secondo executable, with Unix or Windows
/// separators, on any platform.
fn runs_secondo(command: &str) -> bool {
    let name = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let name = name.to_ascii_lowercase();
    name == "secondo" || name == "secondo.exe"
}

fn ask_result(answer: String) -> Value {
    json!({ "answer": answer })
}

/// What each CLI prints for a session it does not have.
const SESSION_NOT_FOUND: [&str; 2] = [
    // Claude Code 2.1.353
    "No conversation found with session ID",
    // codex-cli 0.177.4
    "no rollout found for thread id",
];

/// What fixes a failure that says the CLI has no usable sign-in. Claude
/// Code 2.1.353 prints "Not logged in · Please run /login ..." and
/// codex-cli 0.179.0 "Error: Not logged in. Run `codex login` ...". A
/// rejected API key needs the key fixed, not a login; codex-cli reports a
/// rejected key or token as "unexpected status 401 Unauthorized: ...", which
/// either fixes. For Codex (`refresh_rule`), a token refresh that codex-cli
/// 0.172 rejects ("Your access token could not be refreshed because ...
/// Please sign in again.") needs a login; a refresh that failed for another
/// reason, such as a timeout, does not end that way and stays as it was.
/// Only a line that
/// starts with the message counts, so a warning or panic that mentions it
/// elsewhere does not relabel an unrelated failure.
fn signed_out_fix(text: &str, login: &str, key_var: &str, refresh_rule: bool) -> Option<String> {
    text.lines().find_map(|line| {
        let line = line.trim();
        let line = ["Error: ", "ERROR: "]
            .iter()
            .find_map(|p| line.strip_prefix(p))
            .unwrap_or(line);
        if line.starts_with("Invalid API key") {
            Some(format!("check or unset {key_var}"))
        } else if line.starts_with("unexpected status 401") {
            // Any configured provider answers this way, so name both.
            Some(format!(
                "the credentials were rejected: check {key_var} or the configured \
                 provider's key, or run `{login}`"
            ))
        } else if line.starts_with("Not logged in")
            || (refresh_rule
                && line.starts_with("Your access token could not be refreshed")
                && line.ends_with("Please sign in again."))
        {
            Some(format!("run `{login}`"))
        } else {
            None
        }
    })
}

/// Turn a failure whose own text, or a line of stderr, says the CLI is not
/// signed in into `backend_signed_out`, naming what fixes it. `said` is the
/// backend's error text before secondo adds its prefix.
fn mark_signed_out(
    parsed: &mut Parsed,
    said: Option<&str>,
    exit: &Exit,
    login: &str,
    key_var: &str,
    refresh_rule: bool,
) {
    if let Some(error) = parsed.error.as_mut()
        && error.code == ErrorCode::BackendFailed
        && let Some(fix) = said
            .and_then(|text| signed_out_fix(text, login, key_var, refresh_rule))
            .or_else(|| signed_out_fix(&exit.stderr_tail, login, key_var, refresh_rule))
    {
        error.code = ErrorCode::BackendSignedOut;
        error.retryable = false;
        error.message = format!("{} ({fix})", error.message);
    }
}

/// Turn a failure that says the resumed session does not exist into
/// `session_not_found`.
fn mark_session_not_found(parsed: &mut Parsed, exit: &Exit) {
    if let Some(error) = parsed.error.as_mut() {
        let says = |text: &str| SESSION_NOT_FOUND.iter().any(|m| text.contains(m));
        if says(&exit.stderr_tail) || says(&error.message) {
            error.code = ErrorCode::SessionNotFound;
            error.retryable = false;
            error.message = format!(
                "the backend has no session with the ID given in continue_from ({})",
                error.message
            );
            // There is no session to resume.
            parsed.session = None;
        }
    }
}

/// The error for a run whose output stopped before the event that ends it,
/// as when the machine slept through it (#439). What it printed is not a
/// finished answer, whatever the exit code. Retryable when the backend had
/// begun to answer; output that holds no message may be a CLI secondo
/// cannot read, which a retry does not change.
fn interrupted(exit: &Exit, what: &str, event: &str, answering: bool) -> ErrorInfo {
    let mut message = format!(
        "{what} stopped before it finished: its output has no `{event}` event. Any output \
         included is partial"
    );
    if answering {
        message.push_str("; call again to get a complete result");
    }
    let tail = exit.stderr_tail.trim();
    if !tail.is_empty() {
        message.push_str(": ");
        message.push_str(tail);
    }
    let mut error = ErrorInfo::new(ErrorCode::BackendFailed, message);
    error.retryable = answering;
    error
}

fn backend_failed(exit: &Exit, what: &str) -> ErrorInfo {
    let mut message = match exit.code {
        Some(code) => format!("{what} exited with code {code}"),
        None => format!("{what} ended without an exit code"),
    };
    let tail = exit.stderr_tail.trim();
    if !tail.is_empty() {
        message.push_str(": ");
        message.push_str(tail);
    }
    ErrorInfo::new(ErrorCode::BackendFailed, message)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// Parser for `claude -p --output-format stream-json --verbose`.
pub(crate) struct ClaudeParser {
    shape: Shape,
    session_id: Option<String>,
    /// Whether Claude Code reported the session, so it exists.
    session_seen: bool,
    /// The ID is the caller's `continue_from`, kept when a sign-in failure
    /// stopped the run before it reached the session.
    resumed: bool,
    model: Option<String>,
    result: Option<(bool, String, Option<String>)>,
    /// The result event's `api_error`, such as `no_credential`.
    api_error: Option<String>,
    structured: Option<Value>,
    last_text: Option<String>,
    usage: Option<Usage>,
    unparsed: Vec<String>,
    warnings: Vec<String>,
}

impl ClaudeParser {
    pub(crate) fn new(session_id: Option<String>, warnings: Vec<String>, shape: Shape) -> Self {
        ClaudeParser {
            shape,
            session_id,
            session_seen: false,
            resumed: false,
            model: None,
            result: None,
            api_error: None,
            structured: None,
            last_text: None,
            usage: None,
            unparsed: Vec::new(),
            warnings,
        }
    }
}

impl OutputParser for ClaudeParser {
    fn line(&mut self, line: &str) -> Option<String> {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            if !line.trim().is_empty() {
                self.unparsed.push(line.to_string());
            }
            return None;
        };
        // Claude Code reports an all-zero placeholder when it never started
        // a session (signed out, rejected key); that session does not exist.
        if let Some(id) = event.get("session_id").and_then(Value::as_str)
            && !id.chars().all(|c| c == '0' || c == '-')
        {
            self.session_id = Some(id.to_string());
            self.session_seen = true;
        }
        match event.get("type").and_then(Value::as_str) {
            Some("system") if event.get("subtype").and_then(Value::as_str) == Some("init") => {
                self.model = event
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Some("Claude Code started".to_string())
            }
            Some("assistant") => {
                let content = event
                    .pointer("/message/content")
                    .and_then(Value::as_array)?;
                let mut progress = None;
                for block in content {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(text) = block.get("text").and_then(Value::as_str) {
                                self.last_text = Some(text.to_string());
                                progress = Some(truncate(text, 80));
                            }
                        }
                        Some("tool_use") => {
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                            progress = Some(format!("using {name}"));
                        }
                        _ => {}
                    }
                }
                progress
            }
            Some("result") => {
                let is_error = event
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let text = event
                    .get("result")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let subtype = event
                    .get("subtype")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                self.result = Some((is_error, text, subtype));
                self.api_error = event
                    .get("api_error")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                self.structured = event
                    .get("structured_output")
                    .filter(|v| v.is_object())
                    .cloned();
                if let Some(u) = event.get("usage") {
                    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
                    self.usage = Some(Usage {
                        input_tokens: n("input_tokens")
                            + n("cache_creation_input_tokens")
                            + n("cache_read_input_tokens"),
                        output_tokens: n("output_tokens"),
                        cached_input_tokens: u
                            .get("cache_read_input_tokens")
                            .and_then(Value::as_u64),
                        cost_usd: event.get("total_cost_usd").and_then(Value::as_f64),
                    });
                }
                Some("Claude Code finished".to_string())
            }
            _ => None,
        }
    }

    fn session(&self) -> Option<SessionInfo> {
        // An ID assigned up front is not a session until Claude Code reports it.
        self.session_id
            .as_ref()
            .filter(|_| self.session_seen)
            .map(|id| SessionInfo {
                provider_id: id.clone(),
                resume: format!("claude --resume {id}"),
            })
    }

    fn complete(&self) -> bool {
        self.result.is_some()
    }

    fn finish(self: Box<Self>, exit: &Exit) -> Parsed {
        let session = self.session();
        let kept = self.session_id.clone().filter(|_| self.resumed);
        let mut said = None;
        let no_credential = self.api_error.as_deref() == Some("no_credential");
        let mut parsed = Parsed {
            usage: self.usage,
            session,
            model: self.model,
            warnings: self.warnings,
            ..Parsed::default()
        };
        match self.result {
            Some((false, text, _)) => {
                let (result, raw, warnings) = self.shape.result(text, self.structured);
                parsed.result = result;
                parsed.raw = raw;
                parsed.warnings.extend(warnings);
            }
            Some((true, text, subtype)) => {
                // An error result can carry `subtype: "success"`; that says
                // nothing about the failure, so it is left out.
                let head = match subtype.as_deref() {
                    None | Some("success") => "Claude Code failed".to_string(),
                    Some(what) => format!("Claude Code reported {what}"),
                };
                let message = if text.is_empty() {
                    head
                } else {
                    format!("{head}: {text}")
                };
                parsed.error = Some(ErrorInfo::new(ErrorCode::BackendFailed, message));
                said = Some(text);
            }
            None => {
                let answering = self.last_text.is_some();
                if let Some(text) = self.last_text {
                    let (result, raw, warnings) = self.shape.result(text, None);
                    parsed.result = result;
                    parsed.raw = raw;
                    parsed.warnings.extend(warnings);
                    parsed.warnings.push(
                        "Claude Code ended without a result event; the last message is partial output"
                            .to_string(),
                    );
                }
                if !self.unparsed.is_empty() && parsed.raw.is_none() {
                    parsed.raw = Some(self.unparsed.join("\n"));
                    parsed.warnings.push("output_unparseable".to_string());
                }
                if exit.stopped.is_none() {
                    let printed = parsed.result.is_some() || parsed.raw.is_some();
                    parsed.error = Some(if printed && exit.code.is_none_or(|c| c == 0) {
                        interrupted(exit, "Claude Code", "result", answering)
                    } else {
                        backend_failed(exit, "claude")
                    });
                }
            }
        }
        if parsed.error.is_none() && exit.stopped.is_none() && exit.code.is_some_and(|c| c != 0) {
            parsed.error = Some(backend_failed(exit, "claude"));
        }
        mark_session_not_found(&mut parsed, exit);
        if no_credential
            && let Some(error) = parsed.error.as_mut()
            && error.code == ErrorCode::BackendFailed
        {
            error.code = ErrorCode::BackendSignedOut;
            error.retryable = false;
            error.message = format!("{} (run `claude auth login`)", error.message);
        }
        mark_signed_out(
            &mut parsed,
            said.as_deref(),
            exit,
            "claude auth login",
            "ANTHROPIC_API_KEY",
            false,
        );
        // A sign-in failure never reached the caller's session, so it is
        // still there to continue from once signed in.
        if parsed.session.is_none()
            && parsed
                .error
                .as_ref()
                .is_some_and(|e| e.code == ErrorCode::BackendSignedOut)
            && let Some(id) = kept
        {
            parsed.session = Some(SessionInfo {
                resume: format!("claude --resume {id}"),
                provider_id: id,
            });
        }
        parsed.result = parsed.result.or_else(|| self.shape.known());
        parsed
    }
}

/// Parser for `codex exec --json`.
#[derive(Default)]
pub(crate) struct CodexParser {
    shape: Option<Shape>,
    warnings: Vec<String>,
    thread_id: Option<String>,
    final_answer: Option<String>,
    last_message: Option<String>,
    /// Codex gave its final answer or ended its turn.
    finished: bool,
    usage: Option<Usage>,
    /// A `turn.failed` event was seen.
    turn_failed: bool,
    /// The message of a `turn.failed` event, when it has one.
    failure: Option<String>,
    /// The messages of `error` events since the last `turn.completed`.
    /// Codex prints one for a notice it recovers from, such as a reconnect
    /// attempt, so they fail the run only when no turn completes after them.
    errors: Vec<String>,
    /// An `error` event with no message was seen since the last
    /// `turn.completed`.
    bare_error: bool,
    unparsed: Vec<String>,
}

/// What stands in for the text of a Codex `error` event that has none.
const NO_MESSAGE: &str = "an error event with no message";

impl CodexParser {
    pub(crate) fn new(warnings: Vec<String>, shape: Shape) -> Self {
        CodexParser {
            shape: Some(shape),
            warnings,
            ..CodexParser::default()
        }
    }
}

impl OutputParser for CodexParser {
    fn line(&mut self, line: &str) -> Option<String> {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            if !line.trim().is_empty() {
                self.unparsed.push(line.to_string());
            }
            return None;
        };
        match event.get("type").and_then(Value::as_str) {
            Some("thread.started") => {
                self.thread_id = event
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Some("Codex started".to_string())
            }
            Some("item.started") => {
                let item = event.get("item")?;
                match item.get("type").and_then(Value::as_str) {
                    Some("command_execution") => Some(format!(
                        "running {}",
                        truncate(
                            item.get("command")
                                .and_then(Value::as_str)
                                .unwrap_or("a command"),
                            80
                        )
                    )),
                    _ => None,
                }
            }
            Some("item.completed") => {
                let item = event.get("item")?;
                if item.get("type").and_then(Value::as_str) != Some("agent_message") {
                    return None;
                }
                let text = item.get("text").and_then(Value::as_str)?.to_string();
                if item.get("phase").and_then(Value::as_str) == Some("final_answer") {
                    self.final_answer = Some(text.clone());
                    self.finished = true;
                }
                self.last_message = Some(text.clone());
                Some(truncate(&text, 80))
            }
            Some("turn.completed") => {
                self.finished = true;
                if !self.errors.is_empty() || self.bare_error {
                    let said = if self.errors.is_empty() {
                        NO_MESSAGE.to_string()
                    } else {
                        self.errors.join("; ")
                    };
                    self.warnings.push(format!(
                        "Codex reported an error and then completed its turn: {said}"
                    ));
                    self.errors.clear();
                    self.bare_error = false;
                }
                if let Some(u) = event.get("usage") {
                    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
                    self.usage = Some(Usage {
                        input_tokens: n("input_tokens"),
                        output_tokens: n("output_tokens"),
                        cached_input_tokens: u.get("cached_input_tokens").and_then(Value::as_u64),
                        cost_usd: None,
                    });
                }
                Some("Codex finished".to_string())
            }
            Some("turn.failed") => {
                self.turn_failed = true;
                if let Some(message) = event.pointer("/error/message").and_then(Value::as_str) {
                    self.failure = Some(message.to_string());
                }
                None
            }
            Some("error") => {
                match event.get("message").and_then(Value::as_str) {
                    Some(message) => self.errors.push(message.to_string()),
                    None => self.bare_error = true,
                }
                None
            }
            _ => None,
        }
    }

    fn session(&self) -> Option<SessionInfo> {
        self.thread_id.as_ref().map(|id| SessionInfo {
            provider_id: id.clone(),
            resume: format!("codex resume {id}"),
        })
    }

    fn complete(&self) -> bool {
        self.finished
    }

    fn finish(self: Box<Self>, exit: &Exit) -> Parsed {
        let session = self.session();
        let mut parsed = Parsed {
            usage: self.usage,
            session,
            warnings: self.warnings,
            ..Parsed::default()
        };
        let answer = self.final_answer.or(self.last_message);
        let answering = answer.is_some();
        let shape = self.shape.unwrap_or(Shape::Answer);
        if let Some(answer) = answer {
            let (result, raw, warnings) = shape.result(answer, None);
            parsed.result = result;
            parsed.raw = raw;
            parsed.warnings.extend(warnings);
        }
        if !self.unparsed.is_empty() && parsed.raw.is_none() {
            parsed.raw = Some(self.unparsed.join("\n"));
            parsed.warnings.push("output_unparseable".to_string());
        }
        // A failed turn is the failure. An `error` event is one only when no
        // turn completed after it. The text is the failed turn's own message,
        // or else that of the last such `error` event.
        let failure = self
            .failure
            .or_else(|| self.errors.last().cloned())
            .or_else(|| self.turn_failed.then(|| "turn failed".to_string()))
            .or_else(|| self.bare_error.then(|| NO_MESSAGE.to_string()));
        if exit.stopped.is_none() {
            if let Some(failure) = &failure {
                parsed.error = Some(ErrorInfo::new(
                    ErrorCode::BackendFailed,
                    format!("Codex reported an error: {failure}"),
                ));
            } else if exit.code.is_some_and(|c| c != 0)
                || (parsed.result.is_none() && parsed.raw.is_none())
            {
                parsed.error = Some(backend_failed(exit, "codex"));
            } else if !self.finished {
                parsed.error = Some(interrupted(exit, "Codex", "turn.completed", answering));
            }
        }
        mark_session_not_found(&mut parsed, exit);
        mark_signed_out(
            &mut parsed,
            failure.as_deref(),
            exit,
            "codex login",
            "CODEX_API_KEY",
            true,
        );
        parsed.result = parsed.result.or_else(|| shape.known());
        parsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLAUDE: &str = include_str!("../fixtures/claude-2.1.353-ask.jsonl");
    const CODEX: &str = include_str!("../fixtures/codex-0.177.4-ask.jsonl");

    fn ok_exit() -> Exit {
        Exit {
            code: Some(0),
            stderr_tail: String::new(),
            stopped: None,
        }
    }

    fn feed(parser: &mut dyn OutputParser, text: &str) -> Vec<String> {
        text.lines().filter_map(|l| parser.line(l)).collect()
    }

    /// A parser says its output is complete only from the event that ends
    /// a run, so a backend stopped later still has its result (#590).
    #[test]
    fn a_parser_is_complete_from_the_event_that_ends_the_run() {
        let cut = |text: &str, event: &str| {
            let at = text
                .lines()
                .position(|l| serde_json::from_str::<Value>(l).is_ok_and(|v| v["type"] == event))
                .unwrap();
            let before: Vec<&str> = text.lines().take(at).collect();
            before.join("\n")
        };
        let mut claude = ClaudeParser::new(None, vec![], Shape::Answer);
        assert!(!claude.complete());
        feed(&mut claude, &cut(CLAUDE, "result"));
        assert!(!claude.complete(), "before the result event");
        feed(&mut claude, CLAUDE);
        assert!(claude.complete());

        let mut codex = CodexParser::new(vec![], Shape::Answer);
        assert!(!codex.complete());
        feed(&mut codex, &cut(CODEX, "turn.completed"));
        feed(&mut codex, CODEX);
        assert!(codex.complete());
        // The wrapper that drops the session passes it through.
        let mut wrapped = NoSession(Box::new(CodexParser::new(vec![], Shape::Answer)));
        assert!(!wrapped.complete());
        feed(&mut wrapped, CODEX);
        assert!(wrapped.complete());
    }

    #[test]
    fn claude_fixture_parses() {
        let mut p = ClaudeParser::new(None, vec![], Shape::Answer);
        let progress = feed(&mut p, CLAUDE);
        assert!(progress.iter().any(|m| m == "using Read"));
        let parsed = Box::new(p).finish(&ok_exit());
        assert!(parsed.error.is_none(), "{:?}", parsed.error);
        assert_eq!(
            parsed.result.unwrap()["answer"],
            "The number in notes.txt is 42."
        );
        assert_eq!(parsed.model.as_deref(), Some("claude-opus-5-5"));
        let session = parsed.session.unwrap();
        assert_eq!(session.provider_id, "11111111-2222-4333-8444-555555555555");
        assert!(session.resume.starts_with("claude --resume "));
        let usage = parsed.usage.unwrap();
        assert!(usage.input_tokens > 0);
        assert!(usage.cached_input_tokens.is_some());
        assert!(usage.cost_usd.is_some_and(|c| c > 0.0));
    }

    #[test]
    fn a_signed_out_cli_is_backend_signed_out() {
        let mut p = ClaudeParser::new(None, vec![], Shape::Answer);
        feed(
            &mut p,
            include_str!("../fixtures/claude-2.1.353-signed-out.jsonl"),
        );
        let exit = Exit {
            code: Some(1),
            ..ok_exit()
        };
        let e = Box::new(p).finish(&exit).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendSignedOut, "{e:?}");
        assert!(!e.retryable);
        assert!(e.message.contains("claude auth login"), "{}", e.message);

        let p = CodexParser::new(vec![], Shape::Answer);
        let exit = Exit {
            code: Some(1),
            stderr_tail: include_str!("../fixtures/codex-0.179.0-signed-out.stderr").into(),
            stopped: None,
        };
        let e = Box::new(p).finish(&exit).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendSignedOut, "{e:?}");
        assert!(e.message.contains("codex login"), "{}", e.message);

        // A rejected key is fixed by the key, not a login.
        let mut p = ClaudeParser::new(None, vec![], Shape::Answer);
        p.line(r#"{"type":"result","subtype":"success","is_error":true,"result":"Invalid API key · Fix external API key"}"#);
        let e = Box::new(p).finish(&ok_exit()).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendSignedOut, "{e:?}");
        assert!(e.message.contains("ANTHROPIC_API_KEY"), "{}", e.message);
        // Other failures stay backend_failed.
        let mut p = ClaudeParser::new(None, vec![], Shape::Answer);
        p.line(r#"{"type":"result","subtype":"error_max_turns","is_error":true,"result":"ran out of turns"}"#);
        let e = Box::new(p).finish(&ok_exit()).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendFailed, "{e:?}");
    }

    #[test]
    fn a_rejected_codex_key_is_backend_signed_out() {
        // From a turn.failed event.
        let mut p = CodexParser::new(vec![], Shape::Answer);
        p.line(r#"{"type":"turn.failed","error":{"message":"unexpected status 401 Unauthorized: Incorrect API key provided"}}"#);
        let exit = Exit {
            code: Some(1),
            ..ok_exit()
        };
        let e = Box::new(p).finish(&exit).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendSignedOut, "{e:?}");
        assert!(
            e.message.contains("CODEX_API_KEY") && e.message.contains("codex login"),
            "{}",
            e.message
        );

        // From stderr, as codex-cli 0.145.0 printed it.
        let p = CodexParser::new(vec![], Shape::Answer);
        let exit = Exit {
            code: Some(1),
            stderr_tail: "ERROR: unexpected status 401 Unauthorized: Missing bearer or basic authentication in header, url: https://api.openai.com/v1/responses\n".into(),
            ..ok_exit()
        };
        let e = Box::new(p).finish(&exit).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendSignedOut, "{e:?}");

        // A refresh rejected for a sign-out, from a turn.failed event and
        // from stderr (#301).
        let refresh = "Your access token could not be refreshed because you have since logged out or signed in to another account. Please sign in again.";
        let mut p = CodexParser::new(vec![], Shape::Answer);
        p.line(
            &serde_json::json!({"type": "turn.failed", "error": {"message": refresh}}).to_string(),
        );
        let exit = Exit {
            code: Some(1),
            ..ok_exit()
        };
        let e = Box::new(p).finish(&exit).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendSignedOut, "{e:?}");
        assert!(!e.retryable);
        assert!(e.message.contains("run `codex login`"), "{}", e.message);
        let p = CodexParser::new(vec![], Shape::Answer);
        let exit = Exit {
            code: Some(1),
            stderr_tail: format!("ERROR: {refresh}\n"),
            ..ok_exit()
        };
        let e = Box::new(p).finish(&exit).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendSignedOut, "{e:?}");
        // A refresh line that does not end by saying to sign in again stays
        // backend_failed, and Claude Code does not read Codex's message.
        let p = CodexParser::new(vec![], Shape::Answer);
        let exit = Exit {
            code: Some(1),
            stderr_tail: "ERROR: Your access token could not be refreshed: request timed out. You do not need to sign in again.\n".into(),
            ..ok_exit()
        };
        let e = Box::new(p).finish(&exit).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendFailed, "{e:?}");
        let mut p = ClaudeParser::new(None, vec![], Shape::Answer);
        p.line(r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"failed"}"#);
        let exit = Exit {
            code: Some(1),
            stderr_tail: format!("{refresh}\n"),
            ..ok_exit()
        };
        let e = Box::new(p).finish(&exit).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendFailed, "{e:?}");
        // A refresh that timed out stays backend_failed.
        let p = CodexParser::new(vec![], Shape::Answer);
        let exit = Exit {
            code: Some(1),
            stderr_tail: "ERROR: Your access token could not be refreshed: request timed out\n"
                .into(),
            ..ok_exit()
        };
        let e = Box::new(p).finish(&exit).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendFailed, "{e:?}");

        // Another status stays backend_failed.
        let p = CodexParser::new(vec![], Shape::Answer);
        let exit = Exit {
            code: Some(1),
            stderr_tail: "ERROR: unexpected status 500 Internal Server Error\n".into(),
            ..ok_exit()
        };
        let e = Box::new(p).finish(&exit).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendFailed, "{e:?}");
    }

    #[test]
    fn unrelated_stderr_mentioning_a_sign_in_stays_backend_failed() {
        let mut p = ClaudeParser::new(None, vec![], Shape::Answer);
        p.line(r#"{"type":"result","subtype":"error_max_turns","is_error":true,"result":"ran out of turns"}"#);
        let exit = Exit {
            code: Some(1),
            stderr_tail: "warning: Not logged in to MCP server foo\n".into(),
            ..ok_exit()
        };
        let e = Box::new(p).finish(&exit).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendFailed, "{e:?}");

        let p = ClaudeParser::new(None, vec![], Shape::Answer);
        let exit = Exit {
            code: Some(3),
            stderr_tail: "panic: Not logged in handler blew up\n".into(),
            ..ok_exit()
        };
        let e = Box::new(p).finish(&exit).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendFailed, "{e:?}");
    }

    #[test]
    fn a_signed_out_run_names_no_success_and_no_placeholder_session() {
        let continued = "11111111-2222-4333-8444-555555555555".to_string();
        let mut p = ClaudeParser::new(Some(continued.clone()), vec![], Shape::Answer);
        feed(
            &mut p,
            include_str!("../fixtures/claude-2.1.353-signed-out.jsonl"),
        );
        let exit = Exit {
            code: Some(1),
            ..ok_exit()
        };
        let parsed = Box::new(p).finish(&exit);
        let e = parsed.error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendSignedOut, "{e:?}");
        assert!(
            e.message.starts_with("Claude Code failed: Not logged in"),
            "{}",
            e.message
        );
        // Not the placeholder: a new run has no session.
        assert!(parsed.session.is_none(), "{:?}", parsed.session);

        // A continued run keeps the caller's session.
        let mut p = ClaudeParser {
            resumed: true,
            ..ClaudeParser::new(Some(continued.clone()), vec![], Shape::Answer)
        };
        feed(
            &mut p,
            include_str!("../fixtures/claude-2.1.353-signed-out.jsonl"),
        );
        let session = Box::new(p).finish(&exit).session.unwrap();
        assert_eq!(session.provider_id, continued);

        // Any other failure of a continued run returns no session.
        let mut p = ClaudeParser {
            resumed: true,
            ..ClaudeParser::new(Some(continued), vec![], Shape::Answer)
        };
        p.line(r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"boom"}"#);
        assert!(Box::new(p).finish(&exit).session.is_none());
    }

    #[test]
    fn claude_error_result_fails_the_job() {
        let mut p = ClaudeParser::new(None, vec![], Shape::Answer);
        p.line(r#"{"type":"result","subtype":"error_max_turns","is_error":true,"result":""}"#);
        let parsed = Box::new(p).finish(&ok_exit());
        let e = parsed.error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendFailed);
        assert!(e.message.contains("error_max_turns"));
    }

    /// A run cut short, as by a laptop's sleep, is not a finished review:
    /// it fails, can be retried, and keeps what was printed (#439).
    #[test]
    fn a_run_without_its_last_event_fails_and_keeps_partial_output() {
        let claude = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Reading the diff."}]}}"#;
        let codex = r#"{"type":"item.completed","item":{"type":"agent_message","text":"Reading the diff."}}"#;
        let parsers: [(Box<dyn OutputParser>, &str); 2] = [
            (
                Box::new(ClaudeParser::new(None, vec![], findings_shape())),
                claude,
            ),
            (Box::new(CodexParser::new(vec![], findings_shape())), codex),
        ];
        for (mut p, line) in parsers {
            p.line(line);
            let parsed = p.finish(&ok_exit());
            let error = parsed.error.expect("an unfinished run is an error");
            assert_eq!(error.code, ErrorCode::BackendFailed);
            assert!(error.retryable, "{error:?}");
            assert!(error.message.contains("before it finished"), "{error:?}");
            assert_eq!(parsed.raw.as_deref(), Some("Reading the diff."));
            assert_eq!(
                parsed.result,
                Some(json!({"coverage": {"files_reviewed": ["notes.txt"]}}))
            );
        }
        // Codex's final answer counts as finished without the turn's end.
        let mut p = CodexParser::new(vec![], Shape::Answer);
        p.line(r#"{"type":"item.completed","item":{"type":"agent_message","phase":"final_answer","text":"Four."}}"#);
        assert!(Box::new(p).finish(&ok_exit()).error.is_none());
    }

    #[test]
    fn claude_garbage_is_returned_raw() {
        let mut p = ClaudeParser::new(None, vec![], Shape::Answer);
        p.line("not json at all");
        let parsed = Box::new(p).finish(&Exit {
            code: Some(1),
            stderr_tail: "boom".into(),
            stopped: None,
        });
        assert_eq!(parsed.raw.as_deref(), Some("not json at all"));
        assert!(parsed.warnings.iter().any(|w| w == "output_unparseable"));
        assert!(parsed.error.unwrap().message.contains("boom"));
    }

    #[test]
    fn codex_fixture_parses_final_answer() {
        let mut p = CodexParser::new(vec![], Shape::Answer);
        let progress = feed(&mut p, CODEX);
        assert!(progress.iter().any(|m| m.starts_with("running ")));
        let parsed = Box::new(p).finish(&ok_exit());
        assert!(parsed.error.is_none(), "{:?}", parsed.error);
        assert_eq!(
            parsed.result.unwrap()["answer"],
            "The number in `notes.txt` is 42."
        );
        assert!(parsed.session.unwrap().resume.starts_with("codex resume "));
        let usage = parsed.usage.unwrap();
        assert_eq!(usage.output_tokens, 142);
        assert!(usage.cached_input_tokens.is_some());
        assert!(usage.cost_usd.is_none());
    }

    #[test]
    fn codex_turn_failed_is_an_error() {
        let mut p = CodexParser::new(vec![], Shape::Answer);
        p.line(r#"{"type":"turn.failed","error":{"message":"usage limit reached"}}"#);
        let parsed = Box::new(p).finish(&Exit {
            code: Some(1),
            stderr_tail: String::new(),
            stopped: None,
        });
        assert!(
            parsed
                .error
                .unwrap()
                .message
                .contains("usage limit reached")
        );
    }

    const CODEX_RECONNECT: &str = include_str!("../fixtures/codex-0.180.0-reconnect.jsonl");

    #[test]
    fn codex_error_events_before_a_completed_turn_are_a_warning() {
        // Codex 0.180.0 prints an `error` event for each reconnect attempt,
        // then goes on and completes the turn (#584).
        let mut p = CodexParser::new(vec![], findings_shape());
        feed(&mut p, CODEX_RECONNECT);
        let parsed = Box::new(p).finish(&ok_exit());
        assert!(parsed.error.is_none(), "{:?}", parsed.error);
        assert_eq!(parsed.result.unwrap()["verdict"], "approve");
        let notices: Vec<_> = parsed
            .warnings
            .iter()
            .filter(|w| w.contains("Reconnecting..."))
            .collect();
        assert_eq!(notices.len(), 1, "{:?}", parsed.warnings);
        assert!(notices[0].contains("2/5") && notices[0].contains("5/5"));
    }

    #[test]
    fn a_codex_error_event_with_no_completed_turn_is_an_error() {
        let mut p = CodexParser::new(vec![], Shape::Answer);
        p.line(r#"{"type":"turn.started"}"#);
        p.line(r#"{"type":"error","message":"stream disconnected"}"#);
        let parsed = Box::new(p).finish(&Exit {
            code: Some(1),
            ..ok_exit()
        });
        let e = parsed.error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendFailed, "{e:?}");
        assert!(e.message.contains("stream disconnected"), "{}", e.message);
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);

        // One that comes after the turn completed is not excused by it.
        let mut p = CodexParser::new(vec![], Shape::Answer);
        feed(&mut p, CODEX);
        p.line(r#"{"type":"error","message":"late failure"}"#);
        let e = Box::new(p).finish(&ok_exit()).error.unwrap();
        assert!(e.message.contains("late failure"), "{}", e.message);

        // Nor is one that has no message.
        let mut p = CodexParser::new(vec![], Shape::Answer);
        feed(&mut p, CODEX);
        p.line(r#"{"type":"error"}"#);
        let e = Box::new(p).finish(&ok_exit()).error.unwrap();
        assert_eq!(e.code, ErrorCode::BackendFailed, "{e:?}");

        // With no message and a completed turn after it, it is a warning.
        let mut p = CodexParser::new(vec![], Shape::Answer);
        p.line(r#"{"type":"error"}"#);
        feed(&mut p, CODEX);
        let parsed = Box::new(p).finish(&ok_exit());
        assert!(parsed.error.is_none(), "{:?}", parsed.error);
        assert_eq!(parsed.warnings.len(), 1, "{:?}", parsed.warnings);
    }

    #[test]
    fn a_failed_codex_turn_with_no_message_takes_the_error_events() {
        // Codex prints the cause as an `error` event next to `turn.failed`.
        for lines in [
            [
                r#"{"type":"error","message":"unexpected status 401 Unauthorized"}"#,
                r#"{"type":"turn.failed"}"#,
            ],
            [
                r#"{"type":"turn.failed"}"#,
                r#"{"type":"error","message":"unexpected status 401 Unauthorized"}"#,
            ],
        ] {
            let mut p = CodexParser::new(vec![], Shape::Answer);
            feed(&mut p, &lines.join("\n"));
            let e = Box::new(p)
                .finish(&Exit {
                    code: Some(1),
                    ..ok_exit()
                })
                .error
                .unwrap();
            assert_eq!(e.code, ErrorCode::BackendSignedOut, "{e:?}");
        }

        let mut p = CodexParser::new(vec![], Shape::Answer);
        p.line(r#"{"type":"turn.failed"}"#);
        let e = Box::new(p).finish(&ok_exit()).error.unwrap();
        assert!(e.message.contains("turn failed"), "{}", e.message);
    }

    #[test]
    fn a_codex_error_event_does_not_erase_a_failed_turn() {
        // With no message, and with one: `turn.failed` is what failed.
        for error in [
            r#"{"type":"error"}"#,
            r#"{"type":"error","message":"Reconnecting... 1/5"}"#,
        ] {
            let mut p = CodexParser::new(vec![], Shape::Answer);
            p.line(r#"{"type":"turn.failed","error":{"message":"usage limit reached"}}"#);
            p.line(error);
            let parsed = Box::new(p).finish(&Exit {
                code: Some(1),
                ..ok_exit()
            });
            let message = parsed.error.unwrap().message;
            assert!(message.contains("usage limit reached"), "{message}");
        }

        // A completed turn does not excuse a failed one.
        let mut p = CodexParser::new(vec![], Shape::Answer);
        p.line(r#"{"type":"turn.failed","error":{"message":"usage limit reached"}}"#);
        feed(&mut p, CODEX);
        let message = Box::new(p).finish(&ok_exit()).error.unwrap().message;
        assert!(message.contains("usage limit reached"), "{message}");
    }

    #[test]
    fn claude_args_are_read_only_and_keep_secondo_out() {
        let args = claude_ask_args("sid", Some("opus"), Some("high"));
        let joined = args.join(" ");
        assert!(joined.contains("--permission-mode dontAsk"));
        assert!(joined.contains("--allowedTools Read,Grep,Glob"));
        assert!(joined.contains("--tools Read,Grep,Glob"));
        assert!(joined.contains("--strict-mcp-config"));
        assert!(!joined.contains("--bare"));
        assert!(joined.ends_with("--model opus --effort high"));
    }

    #[test]
    fn codex_args_disable_only_existing_secondo_entries() {
        let entries = secondo_entries_in(
            r#"
[mcp_servers.secondo]
command = "secondo"
args = ["serve"]

[mcp_servers.other]
command = "/usr/bin/other"

[mcp_servers.second-opinion]
command = 'C:\tools\secondo.exe'
"#,
        );
        assert_eq!(
            entries,
            vec!["second-opinion".to_string(), "secondo".to_string()]
        );
        let args = codex_ask_args(Path::new("/w"), None, Some("high"), Some("fast"), &entries);
        let joined = args.join(" ");
        assert!(joined.starts_with("exec --json -C /w -s read-only"));
        assert!(joined.contains("-p fast"));
        assert!(joined.contains(r#"-c model_reasoning_effort="high""#));
        // Quoted as a TOML string, like the resume path, so a value is
        // never read as another TOML type or as more than one key.
        let odd = codex_ask_args(Path::new("/w"), None, Some("a\"\nb=1"), None, &[]);
        let value = odd
            .iter()
            .find_map(|a| a.strip_prefix("model_reasoning_effort="))
            .unwrap();
        let parsed: toml::Table = toml::from_str(&format!("k = {value}")).unwrap();
        assert_eq!(parsed["k"].as_str(), Some("a\"\nb=1"));
        assert!(joined.contains("-c mcp_servers.secondo.enabled=false"));
        assert!(joined.contains("-c mcp_servers.second-opinion.enabled=false"));
        assert!(!joined.contains("mcp_servers.other"));
        assert_eq!(args.last().map(String::as_str), Some("-"));
        assert!(secondo_entries_in("not toml [").is_empty());
    }

    const CLAUDE_REVIEW: &str = include_str!("../fixtures/claude-2.1.353-review.jsonl");
    const CODEX_REVIEW: &str = include_str!("../fixtures/codex-0.177.4-review.jsonl");

    fn findings_shape() -> Shape {
        let mut extra = Map::new();
        extra.insert("coverage".into(), json!({"files_reviewed": ["notes.txt"]}));
        Shape::Findings {
            max_findings: None,
            extra,
            check_root: None,
            dismissals: Vec::new(),
        }
    }

    #[test]
    fn claude_structured_output_becomes_findings() {
        let mut p = ClaudeParser::new(None, vec![], findings_shape());
        feed(&mut p, CLAUDE_REVIEW);
        let parsed = Box::new(p).finish(&ok_exit());
        assert!(parsed.error.is_none(), "{:?}", parsed.error);
        let r = parsed.result.unwrap();
        assert_eq!(r["verdict"], "needs_attention");
        assert!(!r["findings"].as_array().unwrap().is_empty());
        assert_eq!(r["findings"][0]["id"], "f-1");
        assert_eq!(r["coverage"]["files_reviewed"][0], "notes.txt");
    }

    #[test]
    fn codex_final_message_json_becomes_findings() {
        let mut p = CodexParser::new(vec![], findings_shape());
        feed(&mut p, CODEX_REVIEW);
        let parsed = Box::new(p).finish(&ok_exit());
        assert!(parsed.error.is_none(), "{:?}", parsed.error);
        let r = parsed.result.unwrap();
        assert_eq!(r["verdict"], "needs_attention");
        assert_eq!(r["findings"][0]["file"], "notes.txt");
        assert!(r["findings"][0]["fingerprint"].is_string());
    }

    #[test]
    fn findings_text_that_is_not_json_is_raw() {
        let mut p = CodexParser::new(vec![], findings_shape());
        p.line(r#"{"type":"item.completed","item":{"type":"agent_message","phase":"final_answer","text":"Looks fine to me."}}"#);
        let parsed = Box::new(p).finish(&ok_exit());
        assert!(parsed.error.is_none());
        // Coverage is known whatever the backend printed.
        assert_eq!(
            parsed.result,
            Some(json!({"coverage": {"files_reviewed": ["notes.txt"]}}))
        );
        assert_eq!(parsed.raw.as_deref(), Some("Looks fine to me."));
        assert!(parsed.warnings.iter().any(|w| w == "output_unparseable"));
    }

    #[test]
    fn stdout_that_is_not_json_keeps_coverage() {
        let mut p = CodexParser::new(vec![], findings_shape());
        p.line("not an event");
        let parsed = Box::new(p).finish(&ok_exit());
        assert_eq!(parsed.raw.as_deref(), Some("not an event"));
        assert_eq!(
            parsed.result,
            Some(json!({"coverage": {"files_reviewed": ["notes.txt"]}}))
        );
        let mut p = ClaudeParser::new(None, vec![], findings_shape());
        p.line("not an event");
        let parsed = Box::new(p).finish(&ok_exit());
        assert_eq!(parsed.raw.as_deref(), Some("not an event"));
        assert_eq!(
            parsed.result,
            Some(json!({"coverage": {"files_reviewed": ["notes.txt"]}}))
        );
    }

    #[test]
    fn fenced_json_is_accepted() {
        let v = parse_json_text("```json\n{\"a\": 1}\n```").unwrap();
        assert_eq!(v["a"], 1);
    }

    #[test]
    fn structured_args_for_both_backends() {
        let dir = tempfile::tempdir().unwrap();
        let structured = Structured {
            schema: findings::schema(false),
            schema_file: dir.path().join("schema.json"),
            read_dir: Some(dir.path().to_path_buf()),
            max_findings: None,
            extra: Map::new(),
            check_root: None,
            dismissals: Vec::new(),
        };
        let base = AskRequest {
            git_reads: None,
            protect: Vec::new(),
            write_root: None,
            tmp_dir: None,
            backend: BackendKind::Claude,
            program: PathBuf::from("claude"),
            workspace: dir.path().to_path_buf(),
            prompt: "p".into(),
            model: None,
            effort: None,
            profile: None,
            codex_home: Some(dir.path().join("codex-home")),
            cli_version: None,
            structured: Some(structured),
            persist_session: false,
            resume: None,
            warnings: vec![],
            extra_args: vec![],
            inherit_sandbox: false,
            write: Write::None,
        };
        let claude = ask_job(base.clone()).spec.args.join(" ");
        assert!(claude.contains("--json-schema {"));
        assert!(claude.contains("--add-dir"));
        assert!(claude.ends_with("--no-session-persistence"));

        let codex = ask_job(AskRequest {
            protect: Vec::new(),
            write_root: None,
            tmp_dir: None,
            backend: BackendKind::Codex,
            ..base
        })
        .spec
        .args;
        let joined = codex.join(" ");
        assert!(joined.contains("--output-schema"));
        assert!(joined.contains("--ephemeral"));
        assert_eq!(codex.last().map(String::as_str), Some("-"));
        assert!(dir.path().join("schema.json").is_file());
    }

    /// A Codex review or challenge runs under a permission profile that
    /// reads the workspace and the job's files, not the read-only sandbox,
    /// which reads the whole disk (#378).
    #[cfg(not(windows))]
    #[test]
    fn a_codex_review_reads_only_the_workspace_and_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        std::fs::write(ws.join("inside.md"), "i").unwrap();
        let diff = dir.path().join("diff.patch");
        std::fs::write(&diff, "d").unwrap();
        let globby = dir.path().join("[id].ts");
        std::fs::write(&globby, "g").unwrap();
        let gitdir = dir.path().join("repo.git");
        std::fs::create_dir(&gitdir).unwrap();
        let spec = dir.path().join("spec.md");
        std::fs::write(&spec, "s").unwrap();
        let req = AskRequest {
            git_reads: Some(GitReads {
                program: PathBuf::from("/bin/secondo"),
                files: vec![
                    diff.clone(),
                    diff.clone(),
                    ws.join("inside.md"),
                    globby.clone(),
                    // Inside the workspace by name only.
                    ws.join("../spec.md"),
                ],
                git_dir: Some(gitdir.clone()),
            }),
            protect: Vec::new(),
            write_root: None,
            tmp_dir: None,
            backend: BackendKind::Codex,
            program: PathBuf::from("/no/such/codex"),
            workspace: ws.clone(),
            prompt: "review".into(),
            model: None,
            effort: None,
            profile: None,
            codex_home: None,
            cli_version: Some("codex-cli 0.179.0".into()),
            structured: None,
            persist_session: false,
            resume: None,
            warnings: vec![],
            extra_args: vec![],
            inherit_sandbox: false,
            write: Write::None,
        };
        let profile_name = |args: &[String]| {
            args.iter()
                .find_map(|a| a.strip_prefix("default_permissions="))
                .map(|n| n.trim_matches('"').to_string())
        };
        let job = ask_job(req.clone());
        let args = &job.spec.args;
        assert!(!args.iter().any(|a| a == "-s"), "{args:?}");
        assert!(
            !args.iter().any(|a| a.starts_with("sandbox_mode")),
            "{args:?}"
        );
        // A name of its own, so no configured profile can add rules.
        let name = profile_name(args).unwrap();
        assert!(name.starts_with("secondo_read_"), "{name}");
        assert_ne!(
            Some(&name),
            profile_name(&ask_job(req.clone()).spec.args).as_ref()
        );
        let table = args
            .iter()
            .find_map(|a| a.strip_prefix(&format!("permissions.{name}.filesystem=")))
            .unwrap();
        // Valid TOML: no key twice.
        let parsed: toml::Table = toml::from_str(&format!("t = {table}")).expect(table);
        let t = parsed["t"].as_table().unwrap();
        assert_eq!(t[":minimal"].as_str(), Some("read"));
        // The workspace by path: a resumed session restores its own roots.
        assert!(!t.contains_key(":workspace_roots"), "{table}");
        let key = |p: &Path| std::fs::canonicalize(p).unwrap().display().to_string();
        assert_eq!(t[&key(&ws)].as_str(), Some("read"), "{table}");
        assert_eq!(t[&key(&spec)].as_str(), Some("read"), "{table}");
        assert_eq!(t[&key(&diff)].as_str(), Some("read"), "{table}");
        assert_eq!(t[&key(&gitdir)].as_str(), Some("read"), "{table}");
        // Covered by the workspace grant, or unsafe as a pattern: left out.
        assert!(!t.contains_key(&key(&ws.join("inside.md"))), "{table}");
        assert!(!t.contains_key(&key(&globby)), "{table}");
        for tmp in ["/tmp", "/var/tmp", "/private/var/tmp"] {
            if Path::new(tmp).exists() && !cfg!(target_os = "linux") {
                assert_eq!(t[tmp].as_str(), Some("deny"), "{table}");
            }
        }
        assert!(
            job.spec
                .env
                .contains(&("GIT_CONFIG_GLOBAL".to_string(), "/dev/null".to_string()))
        );
        let warnings = job.parser.finish(&ok_exit()).warnings;
        assert!(
            warnings.iter().any(|w| w.contains("[id].ts")),
            "{warnings:?}"
        );
        // Without confinement: the read-only sandbox, and a warning saying why.
        for (why, req) in [
            (
                "`profile`",
                AskRequest {
                    profile: Some("p".into()),
                    ..req.clone()
                },
            ),
            (
                "older than",
                AskRequest {
                    cli_version: Some("0.170.0".into()),
                    ..req.clone()
                },
            ),
            (
                "cannot be read",
                AskRequest {
                    cli_version: None,
                    ..req.clone()
                },
            ),
        ] {
            let job = ask_job(req);
            assert!(job.spec.args.windows(2).any(|w| w == ["-s", "read-only"]));
            assert!(profile_name(&job.spec.args).is_none());
            assert!(job.spec.env.iter().all(|(k, _)| k != "GIT_CONFIG_GLOBAL"));
            let warnings = job.parser.finish(&ok_exit()).warnings;
            assert!(
                warnings.iter().any(|w| w.contains(why)),
                "{why}: {warnings:?}"
            );
        }
        // An ask (no secondo reads) is unchanged.
        let ask = ask_job(AskRequest {
            git_reads: None,
            ..req
        });
        assert!(ask.spec.args.windows(2).any(|w| w == ["-s", "read-only"]));
        assert!(ask.spec.env.iter().all(|(k, _)| k != "GIT_CONFIG_GLOBAL"));
    }

    /// A borrowed object store is read too, or git in the job cannot find
    /// the objects of a `--shared` clone.
    #[test]
    fn git_dir_reads_include_alternates() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let store = root.join("store/objects");
        std::fs::create_dir_all(&store).unwrap();
        let git = root.join("repo/.git");
        std::fs::create_dir_all(git.join("objects/info")).unwrap();
        std::fs::write(
            git.join("objects/info/alternates"),
            "# note\n../../../store/objects\n",
        )
        .unwrap();
        assert_eq!(git_dir_reads(&git), [git.clone(), store]);
    }

    /// A named link is granted as itself and as its target, so the path the
    /// prompt names opens in Linux's sandbox too.
    #[cfg(unix)]
    #[test]
    fn a_named_link_is_granted_as_spelled_and_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir(root.join("ws")).unwrap();
        std::fs::write(root.join("spec.md"), "s").unwrap();
        std::os::unix::fs::symlink(root.join("spec.md"), root.join("link.md")).unwrap();
        let (args, _) = codex_read_profile(
            Path::new("/no/such/codex"),
            &root.join("ws"),
            &[root.join("link.md")],
            None,
        );
        let table = args.last().unwrap();
        for p in ["spec.md", "link.md"] {
            assert!(
                table.contains(&format!(r#""{}"="read""#, root.join(p).display())),
                "{p}: {table}"
            );
        }
    }

    /// A shared temp directory stays denied when the Codex binary is in it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_program_in_shared_temp_does_not_open_it() {
        let (args, warnings) = codex_read_profile(
            Path::new("/tmp/codex"),
            Path::new("/nonexistent-ws"),
            &[],
            None,
        );
        let table = args.last().unwrap();
        assert!(table.contains(r#""/tmp"="deny""#), "{table}");
        assert!(table.contains(r#""/private/tmp"="deny""#), "{table}");
        assert!(
            warnings.iter().any(|w| w.contains("shared temporary")),
            "{warnings:?}"
        );
    }

    /// A session ID is refused unless it is made of the characters the
    /// CLIs emit and cannot be read as an option (#588).
    #[test]
    fn session_ids_are_limited_to_what_the_clis_emit() {
        for id in [
            "1b2dac84-ae7a-4ef4-aa51-f7e99dd0e8fe",
            "01a28cb2-228e-7ef1-afeb-a808da87e0e6",
            "00000000-0000-0000-0000-000000000000",
            "abc",
            "s-1",
            "thread_1",
            "A",
            &"a".repeat(MAX_SESSION_ID_BYTES),
        ] {
            assert!(valid_session_id(id), "{id:?}");
        }
        for id in [
            "",
            "-",
            "--x",
            "--version",
            "-x",
            "_x",
            " abc",
            "abc ",
            "a b",
            "a\tb",
            "a\nb",
            "abc\n--x",
            "a=b",
            "a/b",
            "a.b",
            "a\0b",
            // Dashes and digits that are not ASCII.
            "\u{2010}x",
            "\u{2212}\u{2212}x",
            "a\u{2014}b",
            "\u{ff0d}x",
            "\u{0661}23",
            "caf\u{e9}",
            &"a".repeat(MAX_SESSION_ID_BYTES + 1),
        ] {
            assert!(!valid_session_id(id), "{id:?}");
        }
    }

    /// Every session and thread ID in the recorded CLI output passes, so
    /// the check refuses nothing the CLIs emit today.
    #[test]
    fn recorded_session_ids_are_valid() {
        fn ids(value: &Value, out: &mut Vec<String>) {
            match value {
                Value::Object(map) => {
                    for (key, value) in map {
                        match value.as_str() {
                            Some(id) if ["session_id", "thread_id"].contains(&key.as_str()) => {
                                out.push(id.to_string());
                            }
                            _ => ids(value, out),
                        }
                    }
                }
                Value::Array(items) => items.iter().for_each(|item| ids(item, out)),
                _ => {}
            }
        }
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        let mut found = Vec::new();
        for entry in std::fs::read_dir(fixtures).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "jsonl") {
                continue;
            }
            for line in std::fs::read_to_string(&path).unwrap().lines() {
                if let Ok(value) = serde_json::from_str::<Value>(line) {
                    ids(&value, &mut found);
                }
            }
        }
        assert!(found.len() > 5, "{found:?}");
        for id in &found {
            assert!(valid_session_id(id), "{id:?}");
        }
    }

    /// A resumed Claude Code session is one argument with its flag, so the
    /// ID can never be read as an option of its own (#588).
    #[test]
    fn a_resumed_claude_session_is_one_argument_with_its_flag() {
        let args = claude_job(AskRequest {
            git_reads: None,
            protect: Vec::new(),
            write_root: None,
            tmp_dir: None,
            backend: BackendKind::Claude,
            program: PathBuf::from("cli"),
            workspace: PathBuf::from("/w"),
            prompt: "p".into(),
            model: None,
            effort: None,
            profile: None,
            codex_home: None,
            cli_version: None,
            structured: None,
            persist_session: true,
            resume: Some("abc-1".to_string()),
            warnings: vec![],
            extra_args: vec![],
            inherit_sandbox: false,
            write: Write::None,
        })
        .spec
        .args;
        assert!(args.contains(&"--resume=abc-1".to_string()), "{args:?}");
        assert!(
            !args
                .iter()
                .any(|a| a == "--resume" || a == "--session-id" || a == "abc-1"),
            "{args:?}"
        );
    }

    #[test]
    fn toml_strings_escape_control_characters() {
        let s = toml_string("a\nb\t\"c\\");
        let parsed: toml::Table = toml::from_str(&format!("k = {s}")).unwrap();
        assert_eq!(parsed["k"].as_str(), Some("a\nb\t\"c\\"));
    }

    /// A native Codex review is confined the same way, and reads the
    /// repository's git directory, since the snapshot is a linked worktree.
    #[cfg(not(windows))]
    #[test]
    fn a_native_codex_review_is_confined() {
        let dir = tempfile::tempdir().unwrap();
        let req = |cli_version: Option<&str>| NativeReviewRequest {
            program: PathBuf::from("/no/such/codex"),
            worktree: dir.path().to_path_buf(),
            target: NativeTarget::Base("abc".into()),
            model: None,
            effort: None,
            profile: None,
            codex_home: None,
            max_findings: None,
            extra: Map::new(),
            dismissals: vec![],
            warnings: vec![],
            extra_args: vec![],
            inherit_sandbox: false,
            cli_version: cli_version.map(str::to_string),
        };
        let job = codex_native_review(req(Some("0.179.0")));
        assert!(
            !job.spec.args.iter().any(|a| a.starts_with("sandbox_mode")),
            "{:?}",
            job.spec.args
        );
        assert!(
            job.spec
                .args
                .iter()
                .any(|a| a.starts_with("default_permissions=\"secondo_read_"))
        );
        assert!(job.spec.env.iter().any(|(k, _)| k == "GIT_CONFIG_GLOBAL"));
        let old = codex_native_review(req(Some("0.100.0")));
        assert!(
            old.spec
                .args
                .iter()
                .any(|a| a == r#"sandbox_mode="read-only""#)
        );
        assert!(
            !old.spec
                .args
                .iter()
                .any(|a| a.starts_with("default_permissions"))
        );
    }

    /// The links on the way to the Codex binary, and its install directory,
    /// are readable, or Codex's sandbox helper cannot start.
    #[cfg(unix)]
    #[test]
    fn the_codex_binary_and_its_links_are_readable() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let release = root.join("pkg/releases/1.0/bin");
        std::fs::create_dir_all(&release).unwrap();
        std::fs::write(release.join("codex"), "").unwrap();
        std::os::unix::fs::symlink(root.join("pkg/releases/1.0"), root.join("pkg/current"))
            .unwrap();
        std::fs::create_dir(root.join("bin")).unwrap();
        std::os::unix::fs::symlink(root.join("pkg/current/bin/codex"), root.join("bin/codex"))
            .unwrap();
        let dirs = codex_program_dirs(&root.join("bin/codex"), None);
        for d in [
            root.join("bin"),
            root.join("pkg"),
            root.join("pkg/releases/1.0"),
        ] {
            assert!(dirs.contains(&d), "{d:?} not in {dirs:?}");
        }
        // Never the home directory, an ancestor of it, or `/`: a binary in
        // `~/bin` opens `~/bin` only.
        std::fs::write(root.join("bin/plain"), "").unwrap();
        let dirs = codex_program_dirs(&root.join("bin/plain"), Some(&root));
        assert_eq!(dirs, [root.join("bin")]);
        let dirs = codex_program_dirs(&root.join("bin/codex"), Some(&root.join("pkg")));
        assert!(!dirs.contains(&root.join("pkg")), "{dirs:?}");
        assert!(!dirs.contains(&root), "{dirs:?}");
        assert!(!dirs.iter().any(|d| d.parent().is_none()), "{dirs:?}");
        // A link to the home directory is the home directory.
        let home = root.join("h");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("codex"), "").unwrap();
        std::os::unix::fs::symlink(&home, root.join("alias")).unwrap();
        let dirs = codex_program_dirs(&root.join("alias/codex"), Some(&home));
        assert!(
            !dirs.contains(&root.join("alias")) && !dirs.contains(&home),
            "{dirs:?}"
        );
    }

    #[test]
    fn a_claude_review_reads_git_history_through_secondo_not_a_shell() {
        let dir = tempfile::tempdir().unwrap();
        let req = AskRequest {
            git_reads: Some(GitReads {
                program: PathBuf::from("/bin/secondo"),
                files: vec![PathBuf::from("/jobs/j-1/diff.patch")],
                git_dir: None,
            }),
            protect: Vec::new(),
            write_root: None,
            tmp_dir: None,
            backend: BackendKind::Claude,
            program: PathBuf::from("claude"),
            workspace: dir.path().to_path_buf(),
            prompt: "review".into(),
            model: None,
            effort: None,
            profile: None,
            codex_home: None,
            cli_version: None,
            structured: None,
            persist_session: false,
            resume: None,
            warnings: vec![],
            extra_args: vec![],
            inherit_sandbox: false,
            write: Write::None,
        };
        let job = ask_job(req.clone());
        let args = job.spec.args;
        let value = |flag: &str| {
            args.windows(2)
                .filter(|w| w[0] == flag)
                .map(|w| w[1].clone())
                .collect::<Vec<_>>()
        };
        // No built-in tools: the file tools read any path (#363).
        assert_eq!(value("--tools"), [""], "no built-in tools");
        assert_eq!(value("--allowedTools"), ["mcp__secondo_git"]);
        assert_eq!(value("--disallowedTools"), ["Read,Grep,Glob"]);
        assert!(value("--add-dir").is_empty());
        assert_eq!(value("--setting-sources"), ["user"], "no project hooks");
        assert!(args.iter().any(|a| a == "--strict-mcp-config"));
        let mcp = value("--mcp-config");
        assert_eq!(mcp.len(), 1);
        let mcp: Value = serde_json::from_str(&mcp[0]).unwrap();
        let server = &mcp["mcpServers"]["secondo_git"];
        assert_eq!(server["command"], "/bin/secondo");
        assert_eq!(
            server["args"],
            json!([
                "git-reads",
                "--root",
                dir.path().display().to_string(),
                "--file",
                "/jobs/j-1/diff.patch"
            ])
        );
        assert_eq!(mcp["mcpServers"].as_object().unwrap().len(), 1);
        assert!(job.spec.stdin.unwrap().starts_with(CLAUDE_GIT_READS_NOTE));
        // A write job never gets the git server.
        let write = ask_job(AskRequest {
            write: Write::Workspace,
            ..req
        });
        assert!(!write.spec.args.iter().any(|a| a.contains("secondo_git")));
    }

    #[test]
    fn only_read_only_claude_prompts_say_there_is_no_shell() {
        let dir = tempfile::tempdir().unwrap();
        let base = AskRequest {
            git_reads: None,
            protect: Vec::new(),
            write_root: None,
            tmp_dir: None,
            backend: BackendKind::Claude,
            program: PathBuf::from("claude"),
            workspace: dir.path().to_path_buf(),
            prompt: "the task".into(),
            model: None,
            effort: None,
            profile: None,
            codex_home: Some(dir.path().join("codex-home")),
            cli_version: None,
            structured: None,
            persist_session: false,
            resume: None,
            warnings: vec![],
            extra_args: vec![],
            inherit_sandbox: false,
            write: Write::None,
        };
        let stdin = |req: AskRequest| ask_job(req).spec.stdin.unwrap();
        // Only read-only jobs narrow the tool list; extra `--tools` wins.
        let tools = |req: AskRequest| {
            let args = ask_job(req).spec.args;
            args.windows(2)
                .filter(|w| w[0] == "--tools")
                .map(|w| w[1].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(tools(base.clone()), ["Read,Grep,Glob"]);
        // A workspace-write job lists what a code change needs.
        let write = tools(AskRequest {
            write: Write::Workspace,
            ..base.clone()
        });
        assert_eq!(write.len(), 1);
        assert!(
            write[0].starts_with("Read,Grep,Glob,Edit,Write,NotebookEdit"),
            "{write:?}"
        );
        assert_eq!(
            write[0].ends_with(",Bash"),
            CLAUDE_SANDBOX_AVAILABLE,
            "{write:?}"
        );
        for scheduler in [
            "Task",
            "WebSearch",
            "WebFetch",
            "CronCreate",
            "RemoteTrigger",
        ] {
            assert!(!write[0].split(',').any(|t| t == scheduler), "{write:?}");
        }
        assert!(
            tools(AskRequest {
                write: Write::Workspace,
                extra_args: vec!["--allowedTools".into(), "WebFetch".into()],
                ..base.clone()
            })
            .is_empty()
        );
        for wide in [
            AskRequest {
                write: Write::Full,
                ..base.clone()
            },
            AskRequest {
                inherit_sandbox: true,
                ..base.clone()
            },
        ] {
            assert!(tools(wide).is_empty());
        }
        assert_eq!(
            tools(AskRequest {
                extra_args: vec!["--tools".into(), "Read".into()],
                ..base.clone()
            }),
            ["Read"]
        );
        // Extra arguments that widen the tools are not undone by it.
        for widen in [
            ["--allowedTools", "Bash"],
            ["--permission-mode", "bypassPermissions"],
        ] {
            assert!(
                tools(AskRequest {
                    extra_args: widen.iter().map(|a| a.to_string()).collect(),
                    ..base.clone()
                })
                .is_empty()
            );
        }
        let read_only = stdin(base.clone());
        assert!(read_only.starts_with("You have the Read, Grep and Glob tools only"));
        assert!(read_only.ends_with("the task"));
        assert!(
            read_only.contains("say that you did not run it"),
            "a request to run something is answered honestly: {read_only}"
        );
        for other in [
            AskRequest {
                backend: BackendKind::Codex,
                program: PathBuf::from("codex"),
                ..base.clone()
            },
            AskRequest {
                write: Write::Workspace,
                ..base.clone()
            },
            AskRequest {
                inherit_sandbox: true,
                ..base.clone()
            },
            AskRequest {
                extra_args: vec!["--allowedTools".into(), "Bash".into()],
                ..base.clone()
            },
        ] {
            assert_eq!(stdin(other), "the task");
        }
        // A resumed session that is no longer read-only is told so.
        let resumed = stdin(AskRequest {
            inherit_sandbox: true,
            resume: Some("s-1".into()),
            ..base.clone()
        });
        assert!(resumed.starts_with("The earlier limit"), "{resumed}");
    }

    #[test]
    fn inherit_drops_the_read_only_flags() {
        let dir = tempfile::tempdir().unwrap();
        let base = AskRequest {
            git_reads: None,
            protect: Vec::new(),
            write_root: None,
            tmp_dir: None,
            backend: BackendKind::Claude,
            program: PathBuf::from("claude"),
            workspace: dir.path().to_path_buf(),
            prompt: "p".into(),
            model: None,
            effort: None,
            profile: None,
            codex_home: Some(dir.path().join("codex-home")),
            cli_version: None,
            structured: None,
            persist_session: true,
            resume: None,
            warnings: vec![],
            extra_args: vec![],
            inherit_sandbox: true,
            write: Write::None,
        };
        let job = ask_job(base.clone());
        let claude = job.spec.args.join(" ");
        assert!(
            !claude.contains("dontAsk") && !claude.contains("--allowedTools"),
            "{claude}"
        );
        assert!(claude.contains("--strict-mcp-config"), "{claude}");
        assert_eq!(job.resolved.sandbox, "inherit");

        for resume in [None, Some("t-1".to_string())] {
            let job = ask_job(AskRequest {
                protect: Vec::new(),
                write_root: None,
                tmp_dir: None,
                backend: BackendKind::Codex,
                resume,
                ..base.clone()
            });
            let codex = job.spec.args.join(" ");
            assert!(!codex.contains("read-only"), "{codex}");
            assert_eq!(job.resolved.sandbox, "inherit");
        }
        let job = ask_job(AskRequest {
            protect: Vec::new(),
            write_root: None,
            tmp_dir: None,
            inherit_sandbox: false,
            ..base
        });
        assert!(job.spec.args.join(" ").contains("dontAsk"));
        assert_eq!(job.resolved.sandbox, "read_only");
    }
}

#[test]
fn write_modes_open_exactly_the_sandbox_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let req = |backend, write, resume: Option<&str>| AskRequest {
        git_reads: None,
        protect: Vec::new(),
        write_root: None,
        tmp_dir: None,
        backend,
        program: PathBuf::from("cli"),
        workspace: dir.path().to_path_buf(),
        prompt: "p".into(),
        model: None,
        effort: None,
        profile: None,
        codex_home: Some(dir.path().join("codex-home")),
        cli_version: None,
        structured: None,
        persist_session: true,
        resume: resume.map(str::to_string),
        warnings: vec![],
        extra_args: vec![],
        inherit_sandbox: false,
        write,
    };
    let codex = ask_job(req(BackendKind::Codex, Write::Workspace, None));
    let args = codex.spec.args.join(" ");
    assert!(
        args.contains("-s workspace-write") && !args.contains("read-only"),
        "{args}"
    );
    assert_eq!(codex.resolved.sandbox, "workspace_write");
    let resumed = ask_job(req(BackendKind::Codex, Write::Workspace, Some("t-1")))
        .spec
        .args
        .join(" ");
    assert!(
        resumed.contains(r#"sandbox_mode="workspace-write""#),
        "{resumed}"
    );
    let full = ask_job(req(BackendKind::Codex, Write::Full, None))
        .spec
        .args
        .join(" ");
    assert!(full.contains("-s danger-full-access"), "{full}");

    let claude = ask_job(req(BackendKind::Claude, Write::Workspace, None));
    let args = claude.spec.args.join(" ");
    assert!(args.contains("--permission-mode acceptEdits"), "{args}");
    assert!(!args.contains("dontAsk"), "{args}");
    // File edits are scoped to the working directory: no bare Edit, Write
    // or MultiEdit rule, which would match every path.
    let allowed = &claude.spec.args[claude
        .spec
        .args
        .iter()
        .position(|a| a == "--allowedTools")
        .unwrap()
        + 1];
    let rules: Vec<&str> = allowed.split(',').collect();
    assert!(rules.contains(&"Edit(./**)"), "{allowed}");
    for bare in ["Edit", "Write", "MultiEdit"] {
        assert!(!rules.contains(&bare), "{allowed}");
    }
    if CLAUDE_SANDBOX_AVAILABLE {
        assert!(
            rules.contains(&"Bash") && args.contains(r#""enabled":true"#),
            "{args}"
        );
    } else {
        assert!(!args.contains("Bash"), "{args}");
    }
    // Protected paths become sandbox write denials (where there is a
    // sandbox; on Windows Bash is not allowed and no settings are passed).
    let mut protected = req(BackendKind::Claude, Write::Workspace, None);
    protected.protect = vec![PathBuf::from("/repo/.git/refs")];
    let args = ask_job(protected).spec.args;
    if CLAUDE_SANDBOX_AVAILABLE {
        let settings = &args[args.iter().position(|a| a == "--settings").unwrap() + 1];
        let settings: serde_json::Value = serde_json::from_str(settings).unwrap();
        assert_eq!(settings["sandbox"]["failIfUnavailable"], true, "{settings}");
        assert_eq!(
            settings["sandbox"]["filesystem"]["denyWrite"],
            serde_json::json!(["/repo/.git/refs"]),
            "{settings}"
        );
    }
    // A subdirectory workspace keeps writes allowed in the whole worktree.
    let mut sub = req(BackendKind::Claude, Write::Workspace, None);
    sub.write_root = Some(PathBuf::from("/wt"));
    let args = ask_job(sub).spec.args;
    if CLAUDE_SANDBOX_AVAILABLE {
        let allowed = &args[args.iter().position(|a| a == "--allowedTools").unwrap() + 1];
        assert!(allowed.contains("Edit(//wt/**)"), "{allowed}");
        let settings = &args[args.iter().position(|a| a == "--settings").unwrap() + 1];
        let settings: serde_json::Value = serde_json::from_str(settings).unwrap();
        assert_eq!(
            settings["sandbox"]["filesystem"]["allowWrite"],
            serde_json::json!(["/wt"]),
            "{settings}"
        );
    }
    let mut sub = req(BackendKind::Codex, Write::Workspace, None);
    sub.write_root = Some(PathBuf::from("/wt"));
    let args = ask_job(sub).spec.args.join(" ");
    assert!(
        args.contains(r#"sandbox_workspace_write.writable_roots=["/wt"]"#),
        "{args}"
    );
    // Writes leave out /tmp and $TMPDIR; the run gets its own TMPDIR.
    let mut tmp = req(BackendKind::Codex, Write::Workspace, None);
    tmp.tmp_dir = Some(PathBuf::from("/job/tmp"));
    tmp.extra_args = vec!["--oss".to_string()];
    let job = ask_job(tmp);
    // Every option stays before the trailing `-`, each `-c` next to its value.
    assert_eq!(job.spec.args.last().map(String::as_str), Some("-"));
    for w in job.spec.args.windows(2) {
        if w[0] == "-c" {
            assert!(w[1].contains('='), "{:?}", job.spec.args);
        }
    }
    let args = job.spec.args.join(" ");
    assert!(
        args.contains("sandbox_workspace_write.exclude_slash_tmp=true"),
        "{args}"
    );
    assert!(
        args.contains("sandbox_workspace_write.exclude_tmpdir_env_var=true"),
        "{args}"
    );
    assert!(
        args.contains(r#"sandbox_workspace_write.writable_roots=["/job/tmp"]"#),
        "{args}"
    );
    assert!(
        job.spec
            .env
            .contains(&("TMPDIR".to_string(), "/job/tmp".to_string())),
        "{:?}",
        job.spec.env
    );
    // A read-only run keeps the shared temporary directory.
    let mut ro = req(BackendKind::Codex, Write::None, None);
    ro.tmp_dir = Some(PathBuf::from("/job/tmp"));
    let job = ask_job(ro);
    assert!(!job.spec.args.join(" ").contains("exclude_slash_tmp"));
    assert!(job.spec.env.iter().all(|(k, _)| k != "TMPDIR"));
    let read_only = ask_job(req(BackendKind::Claude, Write::None, None))
        .spec
        .args
        .join(" ");
    assert!(
        read_only.contains("dontAsk") && !read_only.contains("Edit"),
        "{read_only}"
    );
}
