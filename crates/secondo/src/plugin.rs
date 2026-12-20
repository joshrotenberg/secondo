//! `secondo plugin install|uninstall --host claude|codex|all|other`: write
//! the plugin files compiled into this binary to a local marketplace
//! directory and register it with the host's own CLI, or remove both; or
//! print an MCP config for other clients (ADR 11). `secondo doctor`
//! reports what is installed.

use std::path::PathBuf;
use std::process::{Command, ExitCode};

/// The marketplace's name once added, in both hosts.
pub const MARKETPLACE_NAME: &str = "secondo";

/// The plugin in both hosts' marketplaces.
pub const PLUGIN_ID: &str = "secondo@secondo";

/// The MCP config for clients without a plugin.
pub const OTHER_SNIPPET: &str = r#"{
  "mcpServers": {
    "secondo": {
      "command": "secondo",
      "args": ["serve"]
    }
  }
}"#;

/// The hosts `secondo plugin install` knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PluginHost {
    /// Claude Code
    Claude,
    /// Codex
    Codex,
    /// Every supported host found on PATH
    All,
    /// Any other MCP client: print a config snippet
    Other,
}

/// The hosts `secondo plugin uninstall` knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum UninstallHost {
    /// Claude Code
    Claude,
    /// Codex
    Codex,
    /// Every supported host found on PATH
    All,
}

/// Claude Code's settings scope. Codex has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Scope {
    /// Your user settings (Claude Code's default)
    User,
    /// The project's shared settings, `.claude/settings.json`
    Project,
    /// The project's local settings, `.claude/settings.local.json`
    Local,
}

impl Scope {
    fn as_str(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Project => "project",
            Scope::Local => "local",
        }
    }
}

/// Install or uninstall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Write the plugin files, add their marketplace, then install the plugin.
    Install,
    /// Remove the plugin, then the marketplace.
    Uninstall,
}

impl Action {
    fn verb(self) -> &'static str {
        match self {
            Action::Install => "install",
            Action::Uninstall => "uninstall",
        }
    }
}

/// A supported host with a plugin CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    /// Claude Code
    Claude,
    /// Codex
    Codex,
}

impl Host {
    const ALL: [Host; 2] = [Host::Claude, Host::Codex];

    fn name(self) -> &'static str {
        match self {
            Host::Claude => "claude",
            Host::Codex => "codex",
        }
    }

    fn env_var(self) -> &'static str {
        match self {
            Host::Claude => "SECONDO_CLAUDE_BIN",
            Host::Codex => "SECONDO_CODEX_BIN",
        }
    }

    /// The override from the environment, if set.
    fn override_bin(self) -> Option<String> {
        std::env::var(self.env_var()).ok().filter(|v| !v.is_empty())
    }

    /// The program as printed: the override, or the bare name.
    fn program(self) -> String {
        self.override_bin()
            .unwrap_or_else(|| self.name().to_string())
    }

    /// Find the program: an override path as given, otherwise PATH.
    fn locate(self) -> Result<PathBuf, String> {
        match self.override_bin() {
            Some(path) => {
                let p = PathBuf::from(&path);
                if p.is_file() {
                    Ok(p)
                } else {
                    Err(format!(
                        "{} is set to {path}, which does not exist",
                        self.env_var()
                    ))
                }
            }
            None => which::which(self.name()).map_err(|_| {
                format!(
                    "`{}` is not on PATH; install it first, or set {}",
                    self.name(),
                    self.env_var()
                )
            }),
        }
    }
}

/// One host CLI call. A failed optional step warns and the command goes on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// Arguments after the program.
    pub args: Vec<String>,
    /// Whether a failure is only a warning.
    pub optional: bool,
}

fn step(args: &[&str], scope: Option<Scope>, optional: bool) -> Step {
    let mut args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
    if let Some(scope) = scope {
        args.push("--scope".into());
        args.push(scope.as_str().into());
    }
    Step { args, optional }
}

/// The host CLI calls for an action. `scope` is used only for Claude Code,
/// and `root`, the managed marketplace directory, only to install.
pub fn steps(host: Host, action: Action, scope: Option<Scope>, root: &str) -> Vec<Step> {
    let scope = match host {
        Host::Claude => scope,
        Host::Codex => None,
    };
    match (host, action) {
        // Claude Code repoints a `secondo` marketplace from elsewhere (the
        // GitHub one) to this directory, and loads the plugin from it in
        // place; `plugin update` records the new version.
        (Host::Claude, Action::Install) => vec![
            step(&["plugin", "marketplace", "add", root], scope, false),
            step(&["plugin", "install", PLUGIN_ID], scope, false),
            step(
                &["plugin", "update", PLUGIN_ID],
                Some(scope.unwrap_or(Scope::User)),
                true,
            ),
        ],
        // Codex copies the plugin into its cache on every `plugin add`. A
        // `secondo` marketplace from another source is removed first; see
        // `act_on`.
        (Host::Codex, Action::Install) => vec![
            step(&["plugin", "marketplace", "add", root], None, false),
            step(&["plugin", "add", PLUGIN_ID], None, false),
        ],
        // The marketplace may hold nothing else of the user's, but removing
        // it is tidying, not the point.
        (Host::Claude, Action::Uninstall) => vec![
            step(&["plugin", "uninstall", PLUGIN_ID], scope, false),
            step(
                &["plugin", "marketplace", "remove", MARKETPLACE_NAME],
                scope,
                true,
            ),
        ],
        (Host::Codex, Action::Uninstall) => vec![
            step(&["plugin", "remove", PLUGIN_ID], None, false),
            step(
                &["plugin", "marketplace", "remove", MARKETPLACE_NAME],
                None,
                true,
            ),
        ],
    }
}

/// A command as a POSIX shell would read it, for printing: an argument
/// with anything but plain characters is single-quoted.
fn shell_line(program: &str, args: &[String]) -> String {
    std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .map(|a| {
            let plain = !a.is_empty()
                && a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./@:=+,%".contains(c));
            if plain {
                a.to_string()
            } else {
                format!("'{}'", a.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Run steps in order with `run`, which returns whether the call
/// succeeded or why it could not run. Stops at the first failed required
/// step. Returns the warnings, or the error.
pub fn run_steps(
    program: &str,
    steps: &[Step],
    dry_run: bool,
    mut run: impl FnMut(&[String]) -> Result<bool, String>,
) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    for step in steps {
        outln!("$ {}", shell_line(program, &step.args));
        if dry_run {
            continue;
        }
        let problem = match run(&step.args) {
            Ok(true) => continue,
            Ok(false) => format!("`{program} {}` failed", step.args.join(" ")),
            Err(e) => format!("could not run {program}: {e}"),
        };
        if step.optional {
            warnings.push(format!("{problem}; continuing"));
        } else {
            return Err(problem);
        }
    }
    Ok(warnings)
}

/// Whether the plugin is installed where an uninstall with `scope` acts,
/// read from the host's files. For Claude Code that is the scope (user by
/// default), and for project and local scopes the current directory.
/// `None` when that cannot be told.
fn installed(host: Host, scope: Option<Scope>) -> Option<bool> {
    let paths = crate::hosts::SetupPaths::from_env();
    match host {
        Host::Claude => {
            let installs = crate::hosts::claude_installs(paths.claude_dir.as_deref())?;
            let target = scope.unwrap_or(Scope::User).as_str();
            let cwd = std::env::current_dir()
                .ok()
                .map(|d| crate::hosts::canonical(&d));
            // An install applies to the directories inside its project, as
            // `secondo doctor` reads it.
            Some(installs.iter().any(|(s, project)| {
                s == target
                    && (target == "user"
                        || match (project, &cwd) {
                            (Some(p), Some(cwd)) => cwd.starts_with(crate::hosts::canonical(p)),
                            _ => false,
                        })
            }))
        }
        Host::Codex => crate::hosts::codex_installed(paths.codex_home.as_deref()),
    }
}

/// The hosts `--host all` means: every host whose program is found.
fn hosts_for_all(cmd: &str) -> Result<Vec<Host>, String> {
    let mut found = Vec::new();
    let mut absent = Vec::new();
    for host in Host::ALL {
        match host.locate() {
            Ok(_) => found.push(host),
            // A broken override is a mistake to point out, not an absent host.
            Err(e) if host.override_bin().is_some() => {
                errln!("{cmd}: warning: skipping {}: {e}", host.name());
            }
            Err(_) => absent.push(host),
        }
    }
    if !found.is_empty() {
        for host in absent {
            outln!(
                "Skipping {}: not found on PATH (or set {}).",
                host.name(),
                host.env_var()
            );
        }
    }
    if found.is_empty() {
        return Err(
            "found neither `claude` nor `codex` (looked at PATH, SECONDO_CLAUDE_BIN and SECONDO_CODEX_BIN)"
                .into(),
        );
    }
    Ok(found)
}

/// Run one host's steps. Uninstall skips the plugin step when the plugin
/// is not where it acts, and keeps Claude Code's marketplace while any
/// install may still use it. A dry run makes the same choices and only
/// skips running the commands.
fn act_on(
    host: Host,
    action: Action,
    program: &str,
    scope: Option<Scope>,
    root: &std::path::Path,
    dry_run: bool,
) -> Result<Vec<String>, String> {
    let all = steps(host, action, scope, &root.display().to_string());
    let run = |steps: &[Step]| {
        run_steps(program, steps, dry_run, |args| {
            // The child's stdout is passed on through secondo, so a closed
            // reader (`| head`) cannot stop a step that did its work.
            Command::new(program)
                .args(args)
                .stdout(std::process::Stdio::piped())
                .output()
                .map(|o| {
                    out!("{}", String::from_utf8_lossy(&o.stdout));
                    // The host's own reason, when a step fails.
                    let stderr = String::from_utf8_lossy(&o.stderr);
                    if !o.status.success() && !stderr.trim().is_empty() {
                        errln!("{}", stderr.trim_end());
                    }
                    o.status.success()
                })
                .map_err(|e| e.to_string())
        })
    };
    if action == Action::Install {
        // Codex refuses a second source under the same marketplace name.
        if host == Host::Codex
            && let Some(Some(source)) = codex_marketplace_source()
            && !same_dir(std::path::Path::new(&source), root)
        {
            if codex_marketplace_has_options() != Some(false) {
                return Err(format!(
                    "codex's {MARKETPLACE_NAME} marketplace from {source} has options (a ref or sparse paths) secondo would not restore if the install failed; remove it with `codex plugin marketplace remove {MARKETPLACE_NAME}` and run the install again"
                ));
            }
            outln!("Replacing the {MARKETPLACE_NAME} marketplace codex has from {source}.");
            let remove = step(
                &["plugin", "marketplace", "remove", MARKETPLACE_NAME],
                None,
                false,
            );
            run(std::slice::from_ref(&remove))?;
            return match run(&all) {
                Ok(w) => Ok(w),
                // Put the old source back rather than leave none. The new
                // one may have been added before `plugin add` failed.
                Err(e) => {
                    let _ = run(std::slice::from_ref(&step(
                        &["plugin", "marketplace", "remove", MARKETPLACE_NAME],
                        None,
                        true,
                    )));
                    let restore = step(&["plugin", "marketplace", "add", &source], None, false);
                    match run(std::slice::from_ref(&restore)) {
                        Ok(_) => Err(format!("{e}; added the {source} marketplace back")),
                        Err(_) => Err(format!(
                            "{e}; could not add the {source} marketplace back: run `codex plugin marketplace add {source}`"
                        )),
                    }
                }
            };
        }
        return run(&all);
    }
    let (plugin_step, marketplace_step) = all.split_at(1);
    let mut warnings = Vec::new();
    let present = installed(host, scope);
    let place = match host {
        Host::Claude => format!("claude's {} scope", scope.unwrap_or(Scope::User).as_str()),
        Host::Codex => "codex".to_string(),
    };
    let nothing = || outln!("secondo's plugin is not installed in {place}; nothing to remove.");
    if present != Some(false) {
        warnings.extend(run(plugin_step)?);
    }
    if host == Host::Codex {
        if marketplace_present(host) == Some(false) {
            if present == Some(false) {
                nothing();
            }
            return Ok(warnings);
        }
        if present == Some(false) {
            outln!(
                "secondo's plugin is not installed in {place}; removing the {MARKETPLACE_NAME} marketplace it left."
            );
        }
        warnings.extend(run(marketplace_step)?);
        return Ok(warnings);
    }

    // Claude Code declares the marketplace per settings scope and drops its
    // copy, and with it every install from it, when the last declaration
    // goes. A project or local declaration has no other user once that
    // scope's plugin is gone, but it goes while other installs are left
    // only if the user declaration stays to carry them. The user one is
    // kept while any install is left.
    let remove = |s: Scope| {
        step(
            &["plugin", "marketplace", "remove", MARKETPLACE_NAME],
            Some(s),
            true,
        )
    };
    let mut marketplace_steps = Vec::new();
    let paths = crate::hosts::SetupPaths::from_env();
    let mut left = crate::hosts::claude_installs(paths.claude_dir.as_deref());
    // A dry run removed nothing: discount the install it would remove.
    if dry_run
        && present == Some(true)
        && let Some(v) = left.as_mut()
    {
        v.pop();
    }
    let mut kept = None;
    let others_left = !matches!(&left, Some(v) if v.is_empty());
    if let Some(s @ (Scope::Project | Scope::Local)) = scope
        && claude_declared(s) != Some(false)
    {
        // A scope whose settings are the same file (CLAUDE_CONFIG_DIR set
        // to the project's .claude) loses its declaration with this one.
        let file = claude_settings(s);
        let another = [Scope::User, Scope::Project, Scope::Local]
            .into_iter()
            .filter(|&o| o != s)
            .filter(|&o| match (claude_settings(o), &file) {
                (Some(a), Some(b)) => !same_dir(&a, b),
                _ => true,
            })
            .any(|o| claude_declared(o) == Some(true));
        if !others_left || another {
            marketplace_steps.push(remove(s));
        } else {
            outln!(
                "Kept the {MARKETPLACE_NAME} marketplace in claude's {} scope: other installs of secondo use it, and no other settings scope here declares it.",
                s.as_str()
            );
        }
    }
    match left {
        Some(v) if v.is_empty() => {
            if claude_declared(Scope::User) != Some(false) {
                marketplace_steps.push(remove(Scope::User));
            }
        }
        Some(v) => kept = Some(v.len()),
        None => warnings.push(format!(
            "kept the {MARKETPLACE_NAME} marketplace in Claude Code's user settings: could not read Claude Code's installed plugins to tell whether another scope uses it"
        )),
    }
    if present == Some(false) {
        if marketplace_steps.is_empty() {
            nothing();
        } else {
            outln!(
                "secondo's plugin is not installed in {place}; removing the {MARKETPLACE_NAME} marketplace it left."
            );
        }
    }
    warnings.extend(run(&marketplace_steps)?);
    if let Some(n) = kept
        && claude_declared(Scope::User) != Some(false)
    {
        outln!(
            "Kept the {MARKETPLACE_NAME} marketplace in Claude Code's user settings: Claude Code still has {n} other install(s) of secondo, in another scope or project."
        );
    }
    Ok(warnings)
}

/// Whether Claude Code's settings for `scope` declare secondo's marketplace:
/// the user settings, the project settings of the current directory, or the
/// local settings where Claude Code writes them: at the root of the main
/// checkout of the current directory's git repository (also from a linked
/// worktree), beside the project settings on Windows and outside git.
/// `extraKnownMarketplaces` wins over its alias `additionalMarketplaces`.
/// `None` when that cannot be told.
fn claude_declared(scope: Scope) -> Option<bool> {
    let path = claude_settings(scope)?;
    // Only a regular file is read: a FIFO would block.
    match std::fs::metadata(&path) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    }
    let text = std::fs::read_to_string(path).ok()?;
    let value = serde_json::from_str::<serde_json::Value>(&text).ok()?;
    let table = match value.get("extraKnownMarketplaces") {
        Some(t) => t,
        None => &value["additionalMarketplaces"],
    };
    Some(table.get(MARKETPLACE_NAME).is_some())
}

/// Whether two paths name the same file or directory.
fn same_dir(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The settings file Claude Code uses for `scope` here; see
/// [`claude_declared`].
fn claude_settings(scope: Scope) -> Option<PathBuf> {
    Some(match scope {
        Scope::User => crate::hosts::SetupPaths::from_env()
            .claude_dir?
            .join("settings.json"),
        Scope::Project => std::env::current_dir().ok()?.join(".claude/settings.json"),
        Scope::Local => {
            local_settings_dir(std::env::current_dir().ok()?).join(".claude/settings.local.json")
        }
    })
}

/// Where Claude Code keeps the local settings for `cwd`; see
/// [`claude_declared`].
fn local_settings_dir(cwd: PathBuf) -> PathBuf {
    if cfg!(windows) {
        return cwd;
    }
    let mut cmd = secondo_core::git::git_command(&cwd);
    cmd.args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let common = secondo_core::git::run_git(cmd, std::time::Duration::from_secs(10))
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim_end()));
    match common {
        // A non-bare repository: the main checkout is the parent of `.git`,
        // unless that is the home directory, where Claude Code falls back to
        // the current directory. (Its fallback for a root owned by another
        // user is not followed.)
        Some(dir) if dir.file_name().is_some_and(|n| n == ".git") => {
            let root = dir.parent().map(std::path::Path::to_path_buf);
            let home = std::env::var_os("HOME").map(PathBuf::from);
            match root {
                Some(r) if home.as_ref().is_none_or(|h| !same_dir(h, &r)) => r,
                _ => cwd,
            }
        }
        _ => cwd,
    }
}

/// Codex's `secondo` marketplace source from its config.toml: `Some(None)`
/// when there is none, `None` when that cannot be told.
fn codex_marketplace_source() -> Option<Option<String>> {
    let path = crate::hosts::SetupPaths::from_env()
        .codex_home?
        .join("config.toml");
    if !path.exists() {
        return Some(None);
    }
    let table: toml::Table = toml::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
    Some(
        table
            .get("marketplaces")
            .and_then(|m| m.get(MARKETPLACE_NAME))
            .map(|m| {
                m.get("source")
                    .and_then(|s| s.as_str())
                    .unwrap_or_default()
                    .to_string()
            }),
    )
}

/// Whether Codex's `secondo` marketplace entry has settings besides its
/// source. `None` when that cannot be told.
fn codex_marketplace_has_options() -> Option<bool> {
    let path = crate::hosts::SetupPaths::from_env()
        .codex_home?
        .join("config.toml");
    let table: toml::Table = toml::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
    let entry = table
        .get("marketplaces")?
        .get(MARKETPLACE_NAME)?
        .as_table()?;
    Some(
        entry
            .keys()
            .any(|k| !matches!(k.as_str(), "source" | "source_type" | "last_updated")),
    )
}

/// Whether any host still registers `root` as secondo's marketplace: a
/// Claude Code settings scope seen from here, or Codex. `None` when that
/// cannot be told.
fn root_registered(root: &std::path::Path) -> Option<bool> {
    let mut unknown = false;
    for scope in [Scope::User, Scope::Project, Scope::Local] {
        let Some(path) = claude_settings(scope) else {
            continue;
        };
        if !path.exists() {
            continue;
        }
        let Some(value) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        else {
            unknown = true;
            continue;
        };
        for table in ["extraKnownMarketplaces", "additionalMarketplaces"] {
            if let Some(p) = value[table][MARKETPLACE_NAME]["source"]["path"].as_str()
                && same_dir(std::path::Path::new(p), root)
            {
                return Some(true);
            }
        }
    }
    // A Claude Code install left in another project may load from `root`
    // through that project's settings, which are not visible from here.
    match crate::hosts::claude_installs(crate::hosts::SetupPaths::from_env().claude_dir.as_deref())
    {
        Some(v) if !v.is_empty() => return Some(true),
        Some(_) => {}
        None => unknown = true,
    }
    match codex_marketplace_source() {
        Some(Some(s)) if same_dir(std::path::Path::new(&s), root) => return Some(true),
        Some(_) => {}
        None => unknown = true,
    }
    if unknown { None } else { Some(false) }
}

/// Whether Codex's config.toml still has secondo's marketplace. `None`
/// when that cannot be told.
fn marketplace_present(host: Host) -> Option<bool> {
    debug_assert_eq!(host, Host::Codex);
    let path = crate::hosts::SetupPaths::from_env()
        .codex_home?
        .join("config.toml");
    if !path.exists() {
        return Some(false);
    }
    let table: toml::Table = toml::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
    Some(
        table
            .get("marketplaces")
            .and_then(|m| m.get(MARKETPLACE_NAME))
            .is_some(),
    )
}

fn act(action: Action, hosts: &[Host], scope: Option<Scope>, dry_run: bool) -> ExitCode {
    let cmd = format!("secondo plugin {}", action.verb());
    let root = match crate::plugin_files::managed_dir() {
        Ok(root) => root,
        Err(e) => {
            errln!("{cmd}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let version = crate::plugin_files::plugin_version();
    // Held until the hosts are done and the files are written or removed,
    // so an install and an uninstall do not interleave.
    let _lock = if dry_run {
        None
    } else {
        match crate::plugin_files::lock(&root) {
            Ok(lock) => Some(lock),
            Err(e) => {
                errln!("{cmd}: {e}");
                return ExitCode::FAILURE;
            }
        }
    };
    match action {
        Action::Install if dry_run => outln!(
            "Would write secondo's plugin files ({version}) to {}.",
            root.display()
        ),
        Action::Install => match crate::plugin_files::install(&root) {
            Ok(()) => outln!(
                "Wrote secondo's plugin files ({version}) to {}.",
                root.display()
            ),
            Err(e) => {
                errln!("{cmd}: {e}");
                return ExitCode::FAILURE;
            }
        },
        Action::Uninstall => {}
    }
    let mut failed = false;
    for &host in hosts {
        let program = if dry_run {
            host.program()
        } else {
            match host.locate() {
                Ok(path) => path.display().to_string(),
                Err(e) => {
                    errln!("{cmd}: {e}");
                    failed = true;
                    continue;
                }
            }
        };
        match act_on(host, action, &program, scope, &root, dry_run) {
            Ok(warnings) => {
                for w in warnings {
                    errln!("{cmd}: warning: {w}");
                }
                if action == Action::Install && host == Host::Codex {
                    outln!(
                        "Codex runs plugin hooks only after you trust them: open /hooks in Codex and trust secondo's."
                    );
                }
            }
            Err(e) => {
                errln!("{cmd}: {e}");
                failed = true;
            }
        }
    }
    if failed {
        return ExitCode::FAILURE;
    }
    match action {
        Action::Install => {
            outln!(
                "Start a new session for the host to load it. secondo needs the secondo binary on PATH; `secondo doctor` checks the setup."
            )
        }
        Action::Uninstall => {
            remove_files(&root, dry_run, &cmd);
            outln!("Done; the secondo binary and its state are left in place.")
        }
    }
    ExitCode::SUCCESS
}

/// Remove the managed plugin files once no host registers them.
fn remove_files(root: &std::path::Path, dry_run: bool, cmd: &str) {
    if !root.exists() {
        return;
    }
    if dry_run {
        outln!(
            "Would remove the plugin files in {} if no host registers them then.",
            root.display()
        );
        return;
    }
    match root_registered(root) {
        Some(false) => {}
        Some(true) => {
            outln!(
                "Kept the plugin files in {}: a host still registers them.",
                root.display()
            );
            return;
        }
        None => {
            errln!(
                "{cmd}: warning: kept the plugin files in {}: could not read every host's settings to tell whether one still uses them",
                root.display()
            );
            return;
        }
    }
    match crate::plugin_files::remove(root) {
        Ok(crate::plugin_files::Removed::All) => {
            outln!("Removed the plugin files in {}.", root.display())
        }
        Ok(crate::plugin_files::Removed::Nothing) => {}
        Ok(crate::plugin_files::Removed::LeftOthers) => outln!(
            "Left {}: it holds files secondo did not write.",
            root.display()
        ),
        Err(e) => errln!("{cmd}: warning: {e}"),
    }
}

fn check_scope(host: Host, scope: Option<Scope>, cmd: &str) -> Result<(), ExitCode> {
    if host == Host::Codex && scope.is_some() {
        errln!("{cmd}: --scope is for Claude Code; Codex plugins have no scope");
        return Err(ExitCode::from(2));
    }
    Ok(())
}

/// Run `secondo plugin install`.
pub fn install(host: PluginHost, scope: Option<Scope>, dry_run: bool) -> ExitCode {
    let one = match host {
        PluginHost::Other => {
            if scope.is_some() {
                errln!(
                    "secondo plugin install: --scope is for Claude Code; --host other prints a \
                     config snippet for your MCP client"
                );
                return ExitCode::from(2);
            }
            outln!("Add this to your MCP client's config:\n\n{OTHER_SNIPPET}");
            return ExitCode::SUCCESS;
        }
        PluginHost::Claude => Some(Host::Claude),
        PluginHost::Codex => Some(Host::Codex),
        PluginHost::All => None,
    };
    // The project settings are shared, and the marketplace directory is a
    // path on this machine.
    if scope == Some(Scope::Project) && one != Some(Host::Codex) {
        errln!(
            "secondo plugin install: --scope project would put a path on this machine in the \
             project's shared .claude/settings.json; use --scope local for this checkout, or \
             have the project add the GitHub marketplace (see docs/reference.md#plugins)"
        );
        return ExitCode::from(2);
    }
    run(Action::Install, one, scope, dry_run)
}

/// Run `secondo plugin uninstall`.
pub fn uninstall(host: UninstallHost, scope: Option<Scope>, dry_run: bool) -> ExitCode {
    let one = match host {
        UninstallHost::Claude => Some(Host::Claude),
        UninstallHost::Codex => Some(Host::Codex),
        UninstallHost::All => None,
    };
    run(Action::Uninstall, one, scope, dry_run)
}

fn run(action: Action, one: Option<Host>, scope: Option<Scope>, dry_run: bool) -> ExitCode {
    let cmd = format!("secondo plugin {}", action.verb());
    let hosts = match one {
        Some(host) => {
            if let Err(code) = check_scope(host, scope, &cmd) {
                return code;
            }
            vec![host]
        }
        // A dry run of `all` shows both hosts, found or not.
        None if dry_run => Host::ALL.to_vec(),
        None => match hosts_for_all(&cmd) {
            Ok(hosts) => hosts,
            Err(e) => {
                errln!("{cmd}: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    // A project or local scope narrows the request; Codex has only a
    // user-wide plugin, so it is left out.
    let hosts: Vec<Host> = if one.is_none() && matches!(scope, Some(Scope::Project | Scope::Local))
    {
        if hosts.contains(&Host::Codex) {
            outln!(
                "Skipping codex: --scope project|local is for Claude Code, and Codex plugins are user-wide."
            );
        }
        hosts.into_iter().filter(|h| *h != Host::Codex).collect()
    } else {
        hosts
    };
    if hosts.is_empty() {
        errln!(
            "{cmd}: no host left to act on: Claude Code was not found, and Codex has no project or local scope"
        );
        return ExitCode::FAILURE;
    }
    act(action, &hosts, scope, dry_run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_goes_to_claude_only() {
        let claude = steps(Host::Claude, Action::Install, Some(Scope::Project), "/m");
        assert!(
            claude
                .iter()
                .all(|s| s.args.ends_with(&["--scope".into(), "project".into()]))
        );
        let codex = steps(Host::Codex, Action::Install, Some(Scope::Project), "/m");
        assert_eq!(codex[0].args, ["plugin", "marketplace", "add", "/m"]);
        assert!(codex.iter().all(|s| !s.args.contains(&"--scope".into())));
        let un = steps(Host::Codex, Action::Uninstall, None, "/m");
        assert_eq!(un[0].args, ["plugin", "remove", PLUGIN_ID]);
        assert_eq!(un[1].args, ["plugin", "marketplace", "remove", "secondo"]);
    }

    #[test]
    fn printed_commands_quote_paths_with_spaces() {
        let args = [
            "plugin",
            "marketplace",
            "add",
            "/Users/a/Application Support/it's",
        ]
        .map(String::from);
        assert_eq!(
            shell_line("claude", &args),
            r"claude plugin marketplace add '/Users/a/Application Support/it'\''s'"
        );
        assert_eq!(
            shell_line(
                "codex",
                &["plugin".into(), "add".into(), "secondo@secondo".into()]
            ),
            "codex plugin add secondo@secondo"
        );
    }

    #[test]
    fn a_failed_optional_step_warns_and_a_required_one_stops() {
        let install = steps(Host::Claude, Action::Install, None, "/m");
        assert_eq!(install[0].args, ["plugin", "marketplace", "add", "/m"]);
        // `plugin update` is the optional step: its failure only warns.
        let mut calls = 0;
        let out = run_steps("claude", &install, false, |args| {
            calls += 1;
            Ok(args[1] != "update")
        });
        assert_eq!(calls, 3);
        let warnings = out.unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("plugin update"), "{warnings:?}");
        assert!(warnings[0].contains("--scope user"), "{warnings:?}");

        let out = run_steps("claude", &install, false, |args| Ok(args[1] != "install"));
        assert!(out.unwrap_err().contains("plugin install secondo@secondo"));
        let out = run_steps("claude", &install, false, |args| {
            Ok(args[1] != "marketplace")
        });
        assert!(out.unwrap_err().contains("marketplace add /m"));

        let mut calls = 0;
        let out = run_steps("claude", &install, true, |_| {
            calls += 1;
            Ok(false)
        });
        assert!(out.unwrap().is_empty());
        assert_eq!(calls, 0, "a dry run runs nothing");
    }
}
