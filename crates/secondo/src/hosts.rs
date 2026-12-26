//! `secondo doctor` checks of the config files, the state directory and the host plugins,
//! read from files only: no CLI is started.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// The plugin name in both hosts' marketplaces.
const PLUGIN: &str = "secondo@secondo";

/// Codex's names for the hook events secondo's plugin registers.
pub const CODEX_HOOK_EVENTS: [&str; 4] = [
    "session_start",
    "session_end",
    "user_prompt_submit",
    "post_tool_use",
];

/// Seconds a Codex tool call needs beyond `wait_seconds` to return.
const TIMEOUT_MARGIN: u64 = 30;

/// Where the setup checks look.
#[derive(Debug, Clone)]
pub struct SetupPaths {
    /// secondo's state directory, or why there is none.
    pub state_dir: Result<PathBuf, String>,
    /// `~/.claude`.
    pub claude_dir: Option<PathBuf>,
    /// `$CODEX_HOME`, or `~/.codex`.
    pub codex_home: Option<PathBuf>,
}

impl SetupPaths {
    /// From the process environment.
    pub fn from_env() -> SetupPaths {
        let home = secondo_core::home_dir();
        SetupPaths {
            state_dir: secondo_core::default_state_dir(),
            // Claude Code keeps settings and plugins under CLAUDE_CONFIG_DIR.
            claude_dir: std::env::var_os("CLAUDE_CONFIG_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| home.as_ref().map(|h| h.join(".claude"))),
            codex_home: std::env::var_os("CODEX_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| home.map(|h| h.join(".codex"))),
        }
    }
}

/// The config files, the state directory and both host plugins, as
/// `secondo doctor` prints them. Returns the report and whether it has no
/// problems: the config loads, the state directory is usable and no plugin
/// check printed a `problem:` line.
pub fn render_setup(
    paths: &SetupPaths,
    workspace: &Path,
    user_config: Option<&Path>,
) -> (String, bool) {
    // Config first: a file that does not load breaks every paid call.
    let (mut out, config_ok) = crate::doctor::render_config(user_config, workspace);
    let (state, state_ok) = render_state(paths.state_dir.as_deref().map_err(String::as_str));
    out.push_str(&state);
    let mut plugins = render_claude(paths.claude_dir.as_deref(), workspace);
    if let Ok(c) = crate::config::load(user_config, Some(workspace)) {
        let every = c.stop_review_interval_seconds();
        let gate = match c.stop_review() {
            crate::config::StopReview::Block => {
                format!("on, blocks the stop, at most every {every} s")
            }
            crate::config::StopReview::Note => {
                format!("on, suggests a review on the next prompt, at most every {every} s")
            }
            crate::config::StopReview::Off => {
                "off (`[hooks] stop_review = true`, or `\"note\"`, turns it on)".to_string()
            }
        };
        plugins.push_str(&format!("  stop review gate: {gate}\n"));
    }
    let default = crate::serve::DEFAULT_WAIT_SECONDS;
    let longest_wait = crate::config::load(user_config, Some(workspace))
        .map(|c| {
            [
                crate::config::Verb::Ask,
                crate::config::Verb::Review,
                crate::config::Verb::Challenge,
                crate::config::Verb::Delegate,
            ]
            .into_iter()
            // Clamped the way the server clamps a call's wait.
            .map(|v| crate::serve::wait_duration(c.wait_seconds(v)).as_secs())
            .max()
            .unwrap_or(default)
        })
        .unwrap_or(default);
    plugins.push_str(&render_codex(paths.codex_home.as_deref(), longest_wait));
    // An installed plugin that cannot work is as much a failure as an
    // unusable state directory; `next:` steps alone are advice.
    let plugins_ok = !plugins
        .lines()
        .any(|l| l.trim_start().starts_with("problem:"));
    out.push_str(&plugins);
    (out, config_ok && state_ok && plugins_ok)
}

/// The `problem:` and `next:` lines of a report.
pub fn action_lines(report: &str) -> Vec<String> {
    report
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("problem:") || l.starts_with("next:"))
        .map(str::to_string)
        .collect()
}

/// The state directory: where it is and whether secondo can write there.
/// Returns the report and whether it is usable.
pub fn render_state(dir: Result<&Path, &str>) -> (String, bool) {
    let mut out = String::from("state:\n");
    let dir = match dir {
        Ok(dir) => dir,
        Err(e) => {
            let _ = writeln!(out, "  problem: {e}");
            return (out, false);
        }
    };
    let _ = writeln!(out, "  directory: {}", dir.display());
    if !dir.exists() {
        // Created on the first paid call; check the nearest parent instead.
        // The nearest entry that is there at all: a broken symlink counts,
        // and blocks creation as a file does.
        let parent = dir
            .ancestors()
            .find(|p| std::fs::symlink_metadata(p).is_ok());
        if let Some(p) = parent.filter(|p| !p.is_dir()) {
            let _ = writeln!(
                out,
                "  problem: cannot be created: {} is not a directory",
                p.display()
            );
            return (out, false);
        }
        let ok = parent.is_some_and(writable);
        if ok {
            let _ = writeln!(out, "  not created yet; it will be on the first job");
        } else {
            let _ = writeln!(out, "  problem: cannot be created");
        }
        return (out, ok);
    }
    if !dir.is_dir() {
        let _ = writeln!(out, "  problem: not a directory");
        return (out, false);
    }
    if !writable(dir) {
        let _ = writeln!(out, "  problem: not writable");
        return (out, false);
    }
    let db = dir.join("state.db");
    let _ = writeln!(
        out,
        "  database: {}{}",
        db.display(),
        if db.exists() { "" } else { " (none yet)" }
    );
    (out, true)
}

fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".secondo-doctor-{}", std::process::id()));
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// Claude Code's installs of the plugin, as `(scope, projectPath)`, from
/// `installed_plugins.json`; none when the file does not exist. `None` when
/// it cannot be read.
pub fn claude_installs(claude_dir: Option<&Path>) -> Option<Vec<(String, Option<PathBuf>)>> {
    let path = claude_dir?.join("plugins").join("installed_plugins.json");
    if !path.exists() {
        return Some(Vec::new());
    }
    let installed = read_json(&path)?;
    // No entry is no install; an entry of another shape is unknown.
    let entries = match installed.pointer("/plugins").and_then(|p| p.get(PLUGIN)) {
        None => Vec::new(),
        Some(v) => v.as_array()?.clone(),
    };
    Some(
        entries
            .iter()
            .map(|e| {
                (
                    e.get("scope")
                        .and_then(Value::as_str)
                        .unwrap_or("user")
                        .to_string(),
                    e.get("projectPath")
                        .and_then(Value::as_str)
                        .map(PathBuf::from),
                )
            })
            .collect(),
    )
}

/// Whether Codex's `config.toml` lists the plugin; not when the file does
/// not exist. `None` when it cannot be read or parsed.
pub fn codex_installed(codex_home: Option<&Path>) -> Option<bool> {
    let path = codex_home?.join("config.toml");
    if !path.exists() {
        return Some(false);
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let table: toml::Table = toml::from_str(&text).ok()?;
    Some(table.get("plugins").and_then(|p| p.get(PLUGIN)).is_some())
}

/// Claude Code: is the plugin installed for `workspace` and not turned off.
///
/// An install applies when its scope is `user`, or when it is `project` or
/// `local` and its `projectPath` contains `workspace`. `enabledPlugins` is
/// read from the files Claude Code merges, highest precedence first:
/// `<workspace>/.claude/settings.local.json`, `<workspace>/.claude/settings.json`,
/// then `<claude_dir>/settings.json`.
pub fn render_claude(claude_dir: Option<&Path>, workspace: &Path) -> String {
    let mut out = String::from("claude plugin:\n");
    let Some(dir) = claude_dir else {
        let _ = writeln!(out, "  unknown (no home directory)");
        return out;
    };
    let installed = read_json(&dir.join("plugins").join("installed_plugins.json"));
    let entries: Vec<Value> = installed
        .as_ref()
        .and_then(|v| v.pointer("/plugins")?.get(PLUGIN)?.as_array().cloned())
        .unwrap_or_default();
    if entries.is_empty() {
        let _ = writeln!(
            out,
            "  not installed (optional): `secondo plugin install --host claude`"
        );
        return out;
    }
    let Some(entry) = entries.iter().find(|e| claude_applies(e, workspace)) else {
        let paths: Vec<String> = entries
            .iter()
            .filter_map(|e| project_of(e).map(|p| p.display().to_string()))
            .collect();
        let _ = writeln!(
            out,
            "  installed only for {} (not {}); `secondo plugin install --host claude` installs it for every project",
            paths.join(", "),
            workspace.display()
        );
        return out;
    };
    let version = entry
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("unknown version");
    let settings = [
        workspace.join(".claude").join("settings.local.json"),
        workspace.join(".claude").join("settings.json"),
        dir.join("settings.json"),
    ];
    let decided = settings.iter().find_map(|path| {
        read_json(path)
            .and_then(|s| s.pointer("/enabledPlugins")?.get(PLUGIN)?.as_bool())
            .map(|on| (path, on))
    });
    match decided {
        Some((path, false)) => {
            let _ = writeln!(
                out,
                "  installed ({version}) but turned off in {} enabledPlugins",
                path.display()
            );
        }
        _ => {
            let _ = writeln!(out, "  installed ({version})");
        }
    }
    let update = claude_update(entry);
    if let Some(install) = entry.get("installPath").and_then(Value::as_str)
        && let Some(note) = plugin_version_note(
            &Path::new(install)
                .join(".claude-plugin")
                .join("plugin.json"),
            update,
        )
    {
        out.push_str(&note);
    }
    out
}

fn project_of(e: &Value) -> Option<PathBuf> {
    e.get("projectPath")
        .and_then(Value::as_str)
        .map(PathBuf::from)
}

/// Whether a Claude Code install entry applies to `workspace`.
fn claude_applies(e: &Value, workspace: &Path) -> bool {
    match e.get("scope").and_then(Value::as_str) {
        None | Some("user") => true,
        // Compare canonical forms: /tmp and /private/tmp are one directory.
        Some(_) => project_of(e).is_some_and(|p| canonical(workspace).starts_with(canonical(&p))),
    }
}

/// How to update a Claude Code install. It keeps the install's scope; a
/// project install comes from the shared settings, which name the GitHub
/// marketplace.
fn claude_update(entry: &Value) -> &'static str {
    match entry.get("scope").and_then(Value::as_str) {
        Some("local") => {
            "`secondo plugin install --host claude --scope local` in this checkout, and start a new Claude Code session"
        }
        Some("project") => {
            "`claude plugin marketplace update secondo` then `claude plugin update secondo@secondo --scope project`, and start a new Claude Code session"
        }
        _ => "`secondo plugin install --host claude`, and start a new Claude Code session",
    }
}

/// For the session start hook: how the plugin the host loaded differs from
/// this binary, as the problem and the step that fixes it, or `None` when
/// they match or cannot be told. `plugin_root` is the root the host gives
/// its hooks; without it nothing is said, since a guess from the install
/// records can name a copy the host did not load.
pub fn plugin_mismatch(
    claude: bool,
    plugin_root: Option<&Path>,
    paths: &SetupPaths,
) -> Option<(String, String)> {
    let root = plugin_root?;
    let manifest = root
        .join(if claude {
            ".claude-plugin"
        } else {
            ".codex-plugin"
        })
        .join("plugin.json");
    // Another plugin's root, inherited from a parent process, says nothing.
    if read_json(&manifest)?.get("name").and_then(Value::as_str) != Some("secondo") {
        return None;
    }
    let update = if claude {
        // The scope of the install the host loaded, when the records name
        // it; else the command that installs for the user.
        let root = canonical(root);
        paths
            .claude_dir
            .as_deref()
            .and_then(|dir| {
                read_json(&dir.join("plugins").join("installed_plugins.json"))?
                    .pointer("/plugins")?
                    .get(PLUGIN)?
                    .as_array()?
                    .iter()
                    .find(|e| {
                        e.get("installPath")
                            .and_then(Value::as_str)
                            .is_some_and(|p| canonical(Path::new(p)) == root)
                    })
                    .map(claude_update)
            })
            .unwrap_or(
                "`secondo plugin install --host claude`, and start a new Claude Code session",
            )
    } else {
        "`secondo plugin install --host codex`, and start a new Codex session"
    };
    let note = plugin_version_note(&manifest, update)?;
    let mut lines = note.lines().map(str::trim);
    let problem = lines.next()?.to_string();
    let next = lines.next()?.strip_prefix("next: ")?.to_string();
    Some((problem, next))
}

/// A line saying the installed plugin does not match this binary, read
/// from its manifest, with the commands that update it. `None` when they
/// match or the manifest cannot be read.
fn plugin_version_note(manifest: &Path, update: &str) -> Option<String> {
    let manifest = read_json(manifest)?;
    let binary = env!("CARGO_PKG_VERSION");
    // Major, minor and patch; a pre-release or build suffix is ignored.
    let numbers = |v: &str| -> Option<Vec<u64>> {
        v.split(['-', '+'])
            .next()?
            .split('.')
            .map(|n| n.parse().ok())
            .collect()
    };
    let ours = crate::plugin_files::plugin_version();
    // A version is printed in reports and hook lines, so one with other
    // characters (a line break could forge a `next:` line) counts as none.
    let version = manifest.get("version").and_then(Value::as_str).filter(|v| {
        v.len() <= 64
            && v.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))
    });
    match version {
        // The same release from the GitHub marketplace, or these files.
        Some(v) if v == binary || v == ours => None,
        // Installed from another build of this release whose plugin files
        // differ.
        Some(v) if v.split('+').next() == Some(binary) => Some(format!(
            "  plugin version {v} has other plugin files than this secondo build ({ours})\n  next: {update}\n"
        )),
        Some(v) if numbers(v).is_some() && numbers(v) > numbers(binary) => Some(format!(
            "  plugin version {v} is newer than secondo {binary}; its commands, skills and hooks may expect tools this binary lacks\n  next: update the secondo binary the way you installed it, for example `cargo install secondo`\n"
        )),
        Some(v) => Some(format!(
            "  plugin version {v} differs from secondo {binary}; its commands, skills and hooks may not match this binary\n  next: {update}\n"
        )),
        None => Some(format!(
            "  the installed plugin predates versioned releases and may not match secondo {binary}\n  next: {update}\n"
        )),
    }
}

/// Codex: plugin enabled, hooks trusted, tool approval and timeout.
/// `longest_wait` is the longest `wait_seconds` the config gives any verb.
pub fn render_codex(codex_home: Option<&Path>, longest_wait: u64) -> String {
    let mut out = String::from("codex plugin:\n");
    let Some(home) = codex_home else {
        let _ = writeln!(out, "  unknown (no home directory)");
        return out;
    };
    let path = home.join("config.toml");
    // A missing file is no plugin; a broken one is a problem, since Codex
    // itself will not start with it.
    let config: Option<toml::Table> = match std::fs::read_to_string(&path) {
        Err(_) => None,
        Ok(text) => match toml::from_str(&text) {
            Ok(table) => Some(table),
            Err(e) => {
                let line = e
                    .span()
                    .map(|s| text[..s.start.min(text.len())].matches('\n').count() + 1)
                    .map(|n| format!(" (line {n})"))
                    .unwrap_or_default();
                let _ = writeln!(
                    out,
                    "  problem: {} does not parse{line}: {}",
                    path.display(),
                    e.message()
                );
                return out;
            }
        },
    };
    let enabled = config
        .as_ref()
        .and_then(|c| c.get("plugins")?.get(PLUGIN)?.get("enabled")?.as_bool());
    match enabled {
        None => {
            let _ = writeln!(
                out,
                "  not installed (optional): `secondo plugin install --host codex`"
            );
            return out;
        }
        Some(false) => {
            // Hooks and timeouts do not matter while the plugin is off.
            let _ = writeln!(
                out,
                "  installed but disabled; to use it set `enabled = true` under [plugins.\"{PLUGIN}\"] in {}",
                path.display()
            );
            return out;
        }
        Some(true) => {
            let _ = writeln!(out, "  installed and enabled");
        }
    }
    if let Some(dir) = installed_plugin(home)
        && let Some(note) = plugin_version_note(
            &dir.join(".codex-plugin").join("plugin.json"),
            "`secondo plugin install --host codex`, and start a new Codex session",
        )
    {
        out.push_str(&note);
    }

    // Codex runs a plugin hook only while the plugin's files hash to what
    // was approved, so an approval made before the plugin changed no
    // longer counts.
    let content_hash = installed_plugin(home).map(|dir| plugin_content_hash(&dir));
    let states = config
        .as_ref()
        .and_then(|c| c.get("hooks")?.get("state")?.as_table());
    let approval = |event: &str| -> Option<&toml::Value> {
        let prefix = format!("{PLUGIN}:hooks/hooks.json:{event}:");
        states?
            .iter()
            .find(|(k, _)| k.starts_with(&prefix))
            .map(|(_, v)| v)
    };
    // A hook turned off in /hooks keeps its entry, with `enabled = false`.
    let is_off =
        |event: &str| approval(event).and_then(|a| a.get("enabled")?.as_bool()) == Some(false);
    let off: Vec<&str> = CODEX_HOOK_EVENTS
        .iter()
        .copied()
        .filter(|e| is_off(e))
        .collect();
    let stale: Vec<&str> = CODEX_HOOK_EVENTS
        .iter()
        .copied()
        .filter(|event| {
            let approved = approval(event).and_then(|a| a.get("trusted_content_hash")?.as_str());
            matches!((approved, &content_hash), (Some(a), Some(Ok(h))) if a != h)
        })
        .collect();
    let pinned = CODEX_HOOK_EVENTS
        .iter()
        .any(|e| approval(e).is_some_and(|a| a.get("trusted_content_hash").is_some()));
    if let (true, Some(Err(e))) = (pinned, &content_hash) {
        let _ = writeln!(
            out,
            "  problem: could not hash the installed plugin to check its hook approvals: {e}"
        );
    }
    let untrusted: Vec<&str> = CODEX_HOOK_EVENTS
        .iter()
        .copied()
        .filter(|e| approval(e).is_none())
        .collect();
    if !off.is_empty() {
        let _ = writeln!(
            out,
            "  hooks: {} turned off ({}); Codex skips {}",
            off.len(),
            off.join(", "),
            if off.len() == 1 { "it" } else { "them" }
        );
        let _ = writeln!(
            out,
            "  next: open /hooks in Codex and turn secondo's hooks back on"
        );
    }
    if !stale.is_empty() {
        let _ = writeln!(
            out,
            "  hooks: {} approved for an earlier version of the plugin ({}); Codex skips them",
            stale.len(),
            stale.join(", ")
        );
        let _ = writeln!(
            out,
            "  next: the plugin changed since its hooks were approved; open /hooks in Codex and approve them again"
        );
    }
    if untrusted.is_empty() && stale.is_empty() && off.is_empty() {
        let _ = writeln!(out, "  hooks: all {} trusted", CODEX_HOOK_EVENTS.len());
    } else if !untrusted.is_empty() {
        let _ = writeln!(
            out,
            "  hooks: {} not trusted ({}); Codex skips them",
            untrusted.len(),
            untrusted.join(", ")
        );
        let _ = writeln!(
            out,
            "  next: open /hooks in Codex and trust secondo's hooks"
        );
    }

    match installed_mcp(home) {
        Some(server) => {
            let approval = server
                .get("default_tools_approval_mode")
                .and_then(Value::as_str)
                .unwrap_or("not set (Codex asks)");
            let _ = writeln!(out, "  tool approval: {approval}");
            // Codex reads the timeout as seconds, fractions allowed.
            match server.get("tool_timeout_sec").and_then(Value::as_f64) {
                #[allow(clippy::cast_precision_loss)]
                Some(t) if t > (longest_wait + TIMEOUT_MARGIN) as f64 => {
                    let _ = writeln!(out, "  tool timeout: {t} s");
                }
                Some(t) => {
                    let _ = writeln!(
                        out,
                        "  problem: tool_timeout_sec is {t} s, but calls may wait {longest_wait} s; Codex may cut them off. Lower wait_seconds or raise tool_timeout_sec above {}",
                        longest_wait + TIMEOUT_MARGIN
                    );
                }
                None => {
                    let _ = writeln!(
                        out,
                        "  problem: no tool_timeout_sec, so Codex's default applies and may cut off calls that wait {longest_wait} s"
                    );
                }
            }
        }
        None => {
            let _ = writeln!(out, "  installed plugin files not found");
        }
    }
    out
}

/// The most recently installed Codex plugin copy.
fn installed_plugin(home: &Path) -> Option<PathBuf> {
    let cache = home
        .join("plugins")
        .join("cache")
        .join("secondo")
        .join("secondo");
    Some(
        std::fs::read_dir(&cache)
            .ok()?
            .filter_map(Result::ok)
            .filter(|e| e.path().join(".mcp.json").is_file())
            .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())?
            .path(),
    )
}

/// The `secondo` entry of the most recently installed Codex plugin copy.
fn installed_mcp(home: &Path) -> Option<Value> {
    read_json(&installed_plugin(home)?.join(".mcp.json"))?
        .pointer("/mcpServers/secondo")
        .cloned()
}

/// The hash Codex keeps as `trusted_content_hash` when hooks are approved:
/// sha256 over every entry of the plugin directory, depth first in name
/// order, as Codex's `plugin_content_hash` computes it.
fn plugin_content_hash(root: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    if !std::fs::symlink_metadata(root)?.is_dir() {
        return Err(std::io::Error::other("plugin root is not a directory"));
    }
    let mut hash = Sha256::new();
    hash.update(b"codex-plugin-bundle-v1");
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let relative = path.strip_prefix(root).map_err(std::io::Error::other)?;
        if relative
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| {
                matches!(name, "__pycache__" | ".venv")
                    || name.ends_with(".pyc")
                    || name.ends_with(".egg-info")
            })
        {
            continue;
        }
        let name = relative.as_os_str().as_encoded_bytes();
        hash.update((name.len() as u64).to_le_bytes());
        hash.update(name);
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            hash.update(b"directory");
            let mut entries = std::fs::read_dir(&path)?.collect::<Result<Vec<_>, _>>()?;
            entries.sort_by_key(std::fs::DirEntry::file_name);
            pending.extend(entries.iter().rev().map(std::fs::DirEntry::path));
        } else if metadata.is_file() {
            let bytes = std::fs::read(&path)?;
            hash.update(b"file");
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(&bytes);
        } else {
            return Err(std::io::Error::other("unsupported plugin entry type"));
        }
    }
    let digest = hash.finalize();
    Ok(format!(
        "sha256:{}",
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    ))
}

/// `path` with symlinks resolved, or as given when it does not exist.
/// `path` with links resolved, or as given when it cannot be.
pub fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn read_json(path: &Path) -> Option<Value> {
    // A regular file only: a FIFO would hold the reader, and hooks run
    // under a short cap.
    if !path.is_file() {
        return None;
    }
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn state_dir_that_is_a_file_is_not_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state");
        std::fs::write(&file, "").unwrap();
        let (out, ok) = render_state(Ok(&file));
        assert!(!ok && out.contains("problem: not a directory"), "{out}");
        let (out, ok) = render_state(Ok(&file.join("secondo")));
        assert!(
            !ok && out.contains("cannot be created:") && out.contains("is not a directory"),
            "{out}"
        );
    }

    #[test]
    fn the_update_hint_keeps_a_local_install_local() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join("claude");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let install = claude.join("plugins/cache/secondo/secondo/abc");
        write(
            &claude.join("plugins/installed_plugins.json"),
            &serde_json::json!({"plugins": {"secondo@secondo": [
                {"scope": "local", "projectPath": ws, "version": "0.0.1", "installPath": install}
            ]}})
            .to_string(),
        );
        write(
            &install.join(".claude-plugin/plugin.json"),
            r#"{"name":"secondo","version":"0.0.1"}"#,
        );
        let out = render_claude(Some(&claude), &ws);
        assert!(
            out.contains("secondo plugin install --host claude --scope local"),
            "{out}"
        );
    }

    #[test]
    fn an_installed_plugin_of_another_version_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join("claude");
        let install = claude.join("plugins/cache/secondo/secondo/abc");
        write(
            &claude.join("plugins/installed_plugins.json"),
            &serde_json::json!({"plugins": {"secondo@secondo": [
                {"scope": "user", "version": "abc", "installPath": install}
            ]}})
            .to_string(),
        );
        let manifest = install.join(".claude-plugin/plugin.json");
        let ws = dir.path();
        let current = env!("CARGO_PKG_VERSION");

        write(
            &manifest,
            &format!(r#"{{"name":"secondo","version":"{current}"}}"#),
        );
        let out = render_claude(Some(&claude), ws);
        assert!(!out.contains("next:"), "{out}");

        write(&manifest, r#"{"name":"secondo","version":"0.0.1"}"#);
        let out = render_claude(Some(&claude), ws);
        assert!(
            out.contains(&format!(
                "plugin version 0.0.1 differs from secondo {current}"
            )),
            "{out}"
        );
        assert!(
            out.contains("secondo plugin install --host claude"),
            "{out}"
        );

        // This build's own plugin files.
        let ours = crate::plugin_files::plugin_version();
        write(
            &manifest,
            &format!(r#"{{"name":"secondo","version":"{ours}"}}"#),
        );
        let out = render_claude(Some(&claude), ws);
        assert!(!out.contains("next:"), "{out}");
        // Another build of the same release, with other plugin files.
        write(
            &manifest,
            &format!(r#"{{"name":"secondo","version":"{current}+000000000000"}}"#),
        );
        let out = render_claude(Some(&claude), ws);
        assert!(out.contains("has other plugin files"), "{out}");
        assert!(out.contains("secondo plugin install"), "{out}");

        write(&manifest, r#"{"name":"secondo"}"#);
        let out = render_claude(Some(&claude), ws);
        assert!(out.contains("predates versioned releases"), "{out}");

        // A plugin ahead of the binary: update the binary, not the plugin.
        write(&manifest, r#"{"name":"secondo","version":"999.0.0"}"#);
        let out = render_claude(Some(&claude), ws);
        assert!(out.contains("999.0.0 is newer than secondo"), "{out}");
        assert!(out.contains("cargo install secondo"), "{out}");
        assert!(!out.contains("secondo plugin install"), "{out}");

        let codex = dir.path().join("codex");
        write(
            &codex.join("config.toml"),
            "[plugins.\"secondo@secondo\"]\nenabled = true\n",
        );
        let plugin = codex.join("plugins/cache/secondo/secondo/local");
        write(
            &plugin.join(".mcp.json"),
            r#"{"mcpServers":{"secondo":{}}}"#,
        );
        write(
            &plugin.join(".codex-plugin/plugin.json"),
            r#"{"name":"secondo","version":"0.0.1"}"#,
        );
        let out = render_codex(Some(&codex), 120);
        assert!(out.contains("plugin version 0.0.1 differs"), "{out}");
        assert!(out.contains("secondo plugin install --host codex"), "{out}");
    }

    #[test]
    fn the_session_start_check_reads_the_plugin_the_host_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let paths = SetupPaths {
            state_dir: Err(String::new()),
            claude_dir: Some(dir.path().join("claude")),
            codex_home: Some(dir.path().join("codex")),
        };
        let root = dir.path().join("root");
        let claude = root.join(".claude-plugin/plugin.json");
        // No root from the host: nothing to say, even with a stale install.
        assert_eq!(plugin_mismatch(true, None, &paths), None);

        let ours = crate::plugin_files::plugin_version();
        write(
            &claude,
            &format!(r#"{{"name":"secondo","version":"{ours}"}}"#),
        );
        assert_eq!(plugin_mismatch(true, Some(&root), &paths), None);
        write(&claude, r#"{"name":"secondo","version":"0.0.1"}"#);
        let (problem, next) = plugin_mismatch(true, Some(&root), &paths).unwrap();
        assert!(
            problem.starts_with("plugin version 0.0.1 differs"),
            "{problem}"
        );
        assert!(
            next.starts_with("`secondo plugin install --host claude`"),
            "{next}"
        );

        // Another plugin's root says nothing.
        write(&claude, r#"{"name":"other","version":"0.0.1"}"#);
        assert_eq!(plugin_mismatch(true, Some(&root), &paths), None);

        // The fix keeps the scope of the install at this root, not of the
        // first install that applies.
        write(&claude, r#"{"name":"secondo","version":"0.0.1"}"#);
        write(
            &dir.path().join("claude/plugins/installed_plugins.json"),
            &serde_json::json!({"plugins": {"secondo@secondo": [
                {"scope": "user", "installPath": dir.path().join("elsewhere")},
                {"scope": "local", "projectPath": dir.path(), "installPath": root}
            ]}})
            .to_string(),
        );
        let (_, next) = plugin_mismatch(true, Some(&root), &paths).unwrap();
        assert!(next.contains("--scope local"), "{next}");

        // A version that could forge a line counts as none.
        write(
            &claude,
            "{\"name\":\"secondo\",\"version\":\"1\\n  next: rm -rf ~\"}",
        );
        let (problem, next) = plugin_mismatch(true, Some(&root), &paths).unwrap();
        assert!(problem.contains("predates versioned releases"), "{problem}");
        assert!(!next.contains("rm"), "{next}");

        // Codex reads its own manifest.
        write(
            &root.join(".codex-plugin/plugin.json"),
            r#"{"name":"secondo","version":"999.0.0"}"#,
        );
        let (problem, next) = plugin_mismatch(false, Some(&root), &paths).unwrap();
        assert!(problem.contains("is newer than secondo"), "{problem}");
        assert!(next.contains("cargo install secondo"), "{next}");
    }

    #[cfg(unix)]
    #[test]
    fn state_dir_that_is_a_broken_symlink_cannot_be_created() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("state");
        std::os::unix::fs::symlink(dir.path().join("gone"), &link).unwrap();
        let (out, ok) = render_state(Ok(&link));
        assert!(!ok && out.contains("is not a directory"), "{out}");
    }

    #[test]
    fn state_reports_missing_and_writable_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let (out, ok) = render_state(Ok(&dir.path().join("secondo")));
        assert!(ok && out.contains("not created yet"), "{out}");
        let (out, ok) = render_state(Ok(dir.path()));
        assert!(ok && out.contains("(none yet)"), "{out}");
        let (out, ok) = render_state(Err("no state directory"));
        assert!(!ok && out.contains("problem: no state directory"), "{out}");
    }

    #[test]
    fn claude_plugin_installed_disabled_or_missing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(render_claude(Some(dir.path()), dir.path()).contains("not installed"));
        write(
            &dir.path().join("plugins/installed_plugins.json"),
            r#"{"version":2,"plugins":{"secondo@secondo":[{"version":"abc123"}]}}"#,
        );
        let out = render_claude(Some(dir.path()), dir.path());
        assert!(
            out.contains("installed (abc123)") && !out.contains("off"),
            "{out}"
        );
        write(
            &dir.path().join("settings.json"),
            r#"{"enabledPlugins":{"secondo@secondo":false}}"#,
        );
        assert!(render_claude(Some(dir.path()), dir.path()).contains("turned off"));
    }

    #[test]
    fn codex_plugin_trust_approval_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        assert!(render_codex(Some(home), 120).contains("not installed"));

        write(
            &home.join("config.toml"),
            r#"
[plugins."secondo@secondo"]
enabled = true

[hooks.state."secondo@secondo:hooks/hooks.json:session_start:0:0"]
trusted_hash = "sha256:x"

[hooks.state."secondo@secondo:hooks/hooks.json:post_tool_use:0:0"]
trusted_hash = "sha256:y"

[hooks.state."other@other:hooks/hooks.json:session_end:0:0"]
trusted_hash = "sha256:z"
"#,
        );
        write(
            &home.join("plugins/cache/secondo/secondo/local/.mcp.json"),
            r#"{"mcpServers":{"secondo":{"default_tools_approval_mode":"approve","tool_timeout_sec":660}}}"#,
        );
        let out = render_codex(Some(home), 120);
        assert!(out.contains("installed and enabled"), "{out}");
        assert!(
            out.contains("2 not trusted (session_end, user_prompt_submit)"),
            "{out}"
        );
        assert!(out.contains("next: open /hooks"), "{out}");
        assert!(out.contains("tool approval: approve"), "{out}");
        assert!(out.contains("tool timeout: 660 s"), "{out}");

        let out = render_codex(Some(home), 640);
        assert!(out.contains("problem: tool_timeout_sec is 660 s"), "{out}");

        // A fractional timeout is a timeout, not a missing one.
        write(
            &home.join("plugins/cache/secondo/secondo/local/.mcp.json"),
            r#"{"mcpServers":{"secondo":{"tool_timeout_sec":660.5}}}"#,
        );
        let out = render_codex(Some(home), 600);
        assert!(out.contains("tool timeout: 660.5 s"), "{out}");
    }

    #[test]
    fn codex_hooks_approved_for_other_plugin_contents_are_stale() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let plugin = home.join("plugins/cache/secondo/secondo/local");
        write(
            &plugin.join(".mcp.json"),
            r#"{"mcpServers":{"secondo":{}}}"#,
        );
        write(&plugin.join("skills/a/SKILL.md"), "one");
        let current = plugin_content_hash(&plugin).unwrap();
        // Bytecode is left out, as Codex leaves it out.
        write(&plugin.join("__pycache__/x.pyc"), "bytes");
        assert_eq!(plugin_content_hash(&plugin).unwrap(), current);
        let config = |hash: &str| {
            let mut text = "[plugins.\"secondo@secondo\"]\nenabled = true\n".to_string();
            for event in CODEX_HOOK_EVENTS {
                text.push_str(&format!(
                    "[hooks.state.\"secondo@secondo:hooks/hooks.json:{event}:0:0\"]\ntrusted_hash = \"sha256:x\"\ntrusted_content_hash = \"{hash}\"\n"
                ));
            }
            text
        };
        write(&home.join("config.toml"), &config(&current));
        let out = render_codex(Some(home), 120);
        assert!(out.contains("hooks: all 4 trusted"), "{out}");

        // A skill edit changes the hash, and Codex then skips every hook.
        write(&plugin.join("skills/a/SKILL.md"), "two");
        let out = render_codex(Some(home), 120);
        assert!(
            out.contains("4 approved for an earlier version of the plugin"),
            "{out}"
        );
        assert!(out.contains("approve them again"), "{out}");

        // Stale and missing approvals are both reported.
        let text = config(&current).replace(
            "[hooks.state.\"secondo@secondo:hooks/hooks.json:session_end:0:0\"]",
            "[hooks.state.\"other@other:hooks/hooks.json:session_end:0:0\"]",
        );
        write(&home.join("config.toml"), &text);
        let out = render_codex(Some(home), 120);
        assert!(out.contains("3 approved for an earlier version"), "{out}");
        assert!(out.contains("1 not trusted (session_end)"), "{out}");
    }

    #[test]
    fn codex_hook_turned_off_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let mut text = "[plugins.\"secondo@secondo\"]\nenabled = true\n".to_string();
        for event in CODEX_HOOK_EVENTS {
            text.push_str(&format!(
                "[hooks.state.\"secondo@secondo:hooks/hooks.json:{event}:0:0\"]\ntrusted_hash = \"sha256:x\"\n"
            ));
        }
        let text = text.replace(
            "session_end:0:0\"]\n",
            "session_end:0:0\"]\nenabled = false\n",
        );
        write(&home.join("config.toml"), &text);
        let out = render_codex(Some(home), 120);
        assert!(
            out.contains("hooks: 1 turned off (session_end); Codex skips it"),
            "{out}"
        );
        assert!(out.contains("turn secondo's hooks back on"), "{out}");
        assert!(!out.contains("all 4 trusted"), "{out}");
        assert!(!out.contains("not trusted"), "{out}");

        // Off and approved for an earlier plugin: both are reported, since
        // turning it back on alone does not make Codex run it.
        let plugin = home.join("plugins/cache/secondo/secondo/local");
        write(
            &plugin.join(".mcp.json"),
            r#"{"mcpServers":{"secondo":{}}}"#,
        );
        let text = text.replace(
            "enabled = false\n",
            "enabled = false\ntrusted_content_hash = \"sha256:old\"\n",
        );
        write(&home.join("config.toml"), &text);
        let out = render_codex(Some(home), 120);
        assert!(out.contains("1 turned off (session_end)"), "{out}");
        assert!(
            out.contains("1 approved for an earlier version of the plugin (session_end)"),
            "{out}"
        );
    }

    #[test]
    fn plugin_content_hash_matches_codex() {
        // The walk Codex does: depth first, entries in name order.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("b.txt"), "b");
        write(&root.join("a/c.txt"), "c");
        let mut expected = sha2::Sha256::new();
        use sha2::Digest;
        expected.update(b"codex-plugin-bundle-v1");
        for (name, kind, body) in [
            ("", "directory", None),
            ("a", "directory", None),
            // Codex hashes the path as the platform spells it.
            (
                Path::new("a").join("c.txt").to_str().unwrap(),
                "file",
                Some("c"),
            ),
            ("b.txt", "file", Some("b")),
        ] {
            expected.update((name.len() as u64).to_le_bytes());
            expected.update(name.as_bytes());
            expected.update(kind.as_bytes());
            if let Some(body) = body {
                expected.update((body.len() as u64).to_le_bytes());
                expected.update(body.as_bytes());
            }
        }
        let expected: String = expected
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            plugin_content_hash(root).unwrap(),
            format!("sha256:{expected}")
        );
    }

    #[test]
    fn setup_counts_the_delegate_wait() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex");
        write(
            &home.join("config.toml"),
            "[plugins.\"secondo@secondo\"]\nenabled = true\n",
        );
        write(
            &home.join("plugins/cache/secondo/secondo/local/.mcp.json"),
            r#"{"mcpServers":{"secondo":{"tool_timeout_sec":300}}}"#,
        );
        let user = dir.path().join("config.toml");
        std::fs::write(&user, "[delegate]\nwait_seconds = 600\n").unwrap();
        let paths = SetupPaths {
            state_dir: Ok(dir.path().join("state")),
            claude_dir: None,
            codex_home: Some(home),
        };
        let (out, _) = render_setup(&paths, dir.path(), Some(&user));
        assert!(out.contains("calls may wait 600 s"), "{out}");
    }

    #[test]
    fn setup_reports_a_wait_above_the_limit_as_a_config_problem() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex");
        write(
            &home.join("config.toml"),
            "[plugins.\"secondo@secondo\"]\nenabled = true\n",
        );
        write(
            &home.join("plugins/cache/secondo/secondo/local/.mcp.json"),
            r#"{"mcpServers":{"secondo":{"tool_timeout_sec":660}}}"#,
        );
        let user = dir.path().join("config.toml");
        std::fs::write(&user, "wait_seconds = 900\n").unwrap();
        let paths = SetupPaths {
            state_dir: Ok(dir.path().join("state")),
            claude_dir: None,
            codex_home: Some(home),
        };
        let (out, ok) = render_setup(&paths, dir.path(), Some(&user));
        // A wait above 600 s is a config problem now, not clamped quietly;
        // the timeout check falls back to the default wait.
        assert!(out.contains("wait_seconds: must be 0 to 600"), "{out}");
        assert!(out.contains("tool timeout: 660 s"), "{out}");
        assert!(!out.contains("problem: tool_timeout_sec"), "{out}");
        assert!(!ok, "{out}");

        std::fs::write(&user, "wait_seconds = 120\n").unwrap();
        let (out, ok) = render_setup(&paths, dir.path(), Some(&user));
        assert!(ok, "{out}");

        // A plugin problem fails the report.
        let codex = paths.codex_home.clone().unwrap();
        write(&codex.join("config.toml"), "not toml [[[\n");
        let (out, ok) = render_setup(&paths, dir.path(), Some(&user));
        assert!(out.contains("problem:") && !ok, "{out}");
    }

    #[test]
    fn codex_broken_config_is_a_problem_and_disabled_is_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        write(&home.join("config.toml"), "model = \"x\"\nnot toml [[[\n");
        let out = render_codex(Some(home), 120);
        assert!(
            out.contains("problem:") && out.contains("does not parse (line 2)"),
            "{out}"
        );
        assert!(!out.contains("not installed"), "{out}");

        write(
            &home.join("config.toml"),
            "[plugins.\"secondo@secondo\"]\nenabled = false\n",
        );
        let out = render_codex(Some(home), 120);
        assert_eq!(out.lines().count(), 2, "{out}");
        assert!(out.contains("enabled = true"), "{out}");
        assert!(action_lines(&out).is_empty(), "{out}");
    }

    #[test]
    fn claude_plugin_scope_and_settings_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join("config");
        let project = dir.path().join("proj");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&project).unwrap();
        let installed = claude.join("plugins/installed_plugins.json");
        write(
            &installed,
            &format!(
                r#"{{"version":2,"plugins":{{"secondo@secondo":[{{"scope":"project","projectPath":{:?},"version":"p1"}}]}}}}"#,
                elsewhere.display().to_string()
            ),
        );
        let out = render_claude(Some(&claude), &project);
        assert!(
            out.contains("installed only for") && out.contains("elsewhere"),
            "{out}"
        );
        let out = render_claude(Some(&claude), &elsewhere.join("sub"));
        assert!(out.contains("installed (p1)"), "{out}");

        write(
            &installed,
            r#"{"version":2,"plugins":{"secondo@secondo":[{"scope":"user","version":"u1"}]}}"#,
        );
        assert!(render_claude(Some(&claude), &project).contains("installed (u1)\n"));

        // User settings turn it off; project local settings win over that.
        write(
            &claude.join("settings.json"),
            r#"{"enabledPlugins":{"secondo@secondo":false}}"#,
        );
        assert!(render_claude(Some(&claude), &project).contains("turned off"));
        write(
            &project.join(".claude/settings.local.json"),
            r#"{"enabledPlugins":{"secondo@secondo":true}}"#,
        );
        assert!(render_claude(Some(&claude), &project).contains("installed (u1)\n"));
        write(
            &project.join(".claude/settings.local.json"),
            r#"{"enabledPlugins":{"secondo@secondo":false}}"#,
        );
        let out = render_claude(Some(&claude), &project);
        assert!(
            out.contains("turned off") && out.contains("settings.local.json"),
            "{out}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn claude_project_scope_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir_all(real.join("proj")).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let claude = dir.path().join("config");
        write(
            &claude.join("plugins/installed_plugins.json"),
            &format!(
                r#"{{"version":2,"plugins":{{"secondo@secondo":[{{"scope":"project","projectPath":{:?},"version":"v9"}}]}}}}"#,
                link.join("proj").display().to_string()
            ),
        );
        let out = render_claude(Some(&claude), &real.join("proj"));
        assert!(out.contains("installed (v9)"), "{out}");
        let out = render_claude(Some(&claude), &link.join("proj"));
        assert!(out.contains("installed (v9)"), "{out}");
    }

    #[test]
    fn setup_reports_config_problems_as_actions() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        std::fs::write(&user, "wait_seconds = -5\n").unwrap();
        let paths = SetupPaths {
            state_dir: Ok(dir.path().join("state")),
            claude_dir: None,
            codex_home: None,
        };
        let (out, ok) = render_setup(&paths, dir.path(), Some(&user));
        assert!(!ok, "{out}");
        assert!(out.starts_with("config:\n"), "{out}");
        let actions = action_lines(&out);
        assert!(
            actions
                .iter()
                .any(|a| a.starts_with("problem:") && a.contains("wait_seconds")),
            "{actions:?}"
        );
    }
}
