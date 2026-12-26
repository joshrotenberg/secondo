//! The host plugins in `crates/secondo/plugins/` and the marketplaces that list them.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

/// The secondo binary, kept away from the real setup: its state directory
/// (where `plugin install` writes the plugin files) and the hosts' config
/// are temporary unless a test sets them.
fn bin() -> Command {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| tempfile::tempdir().unwrap()).path();
    let mut c = Command::new(env!("CARGO_BIN_EXE_secondo"));
    c.env("SECONDO_STATE_DIR", home.join("state"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("CODEX_HOME", home.join("codex"));
    c
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A text file with line endings normalized, for checkouts that turn LF
/// into CRLF.
fn text(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .replace("\r\n", "\n")
}

fn json(path: &str) -> Value {
    let p = root().join(path);
    let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// Tool names registered by the server, read from its source.
fn tools() -> Vec<String> {
    let mut out = Vec::new();
    for src in ["src/serve.rs", "src/review.rs"] {
        let text =
            std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(src)).unwrap();
        for part in text.split("ToolBuilder::new(\"").skip(1) {
            out.push(part.split('"').next().unwrap().to_string());
        }
    }
    assert!(out.len() >= 7, "{out:?}");
    out
}

#[test]
fn marketplaces_point_at_the_plugins() {
    let claude = json(".claude-plugin/marketplace.json");
    let source = claude["plugins"][0]["source"].as_str().unwrap();
    assert!(
        root()
            .join(source)
            .join(".claude-plugin/plugin.json")
            .is_file()
    );
    let codex = json(".agents/plugins/marketplace.json");
    let source = codex["plugins"][0]["source"]["path"].as_str().unwrap();
    assert!(
        root()
            .join(source)
            .join(".codex-plugin/plugin.json")
            .is_file()
    );
    for m in [&claude, &codex] {
        assert_eq!(m["name"], "secondo");
        assert_eq!(m["plugins"][0]["name"], "secondo");
    }
}

#[test]
fn plugin_versions_match_the_release() {
    // The release-pr job in release-plz.yml sets them on the release PR.
    for path in [
        "crates/secondo/plugins/claude/.claude-plugin/plugin.json",
        "crates/secondo/plugins/codex/.codex-plugin/plugin.json",
    ] {
        assert_eq!(json(path)["version"], env!("CARGO_PKG_VERSION"), "{path}");
    }
}

#[test]
fn codex_manifest_paths_resolve() {
    let m = json("crates/secondo/plugins/codex/.codex-plugin/plugin.json");
    for key in ["hooks", "mcpServers", "skills"] {
        let rel = m[key].as_str().unwrap();
        assert!(
            root()
                .join("crates/secondo/plugins/codex")
                .join(rel)
                .exists(),
            "{key}: {rel}"
        );
    }
}

#[test]
fn mcp_entries_run_secondo_serve() {
    for host in ["claude", "codex"] {
        let m = json(&format!("crates/secondo/plugins/{host}/.mcp.json"));
        let s = &m["mcpServers"]["secondo"];
        assert_eq!(s["command"], "secondo");
        assert_eq!(s["args"], serde_json::json!(["serve"]));
    }
    let codex = json("crates/secondo/plugins/codex/.mcp.json");
    let s = &codex["mcpServers"]["secondo"];
    // With approval_policy never, codex exec fails MCP calls unless approved.
    assert_eq!(s["default_tools_approval_mode"], "approve");
    // Longer than the longest wait_seconds (600), so a waiting call is not cut.
    assert!(s["tool_timeout_sec"].as_u64().unwrap() > 600);
}

#[test]
fn hooks_name_their_host_and_handled_events() {
    let common = [
        "SessionStart",
        "SessionEnd",
        "UserPromptSubmit",
        "PostToolUse",
    ];
    for host in ["claude", "codex"] {
        // The stop gate is Claude only: Codex's block-stop output is unverified.
        let mut handled = common.to_vec();
        if host == "claude" {
            handled.push("Stop");
            // The commit trigger records HEAD before a `Bash` call (#400).
            handled.push("PreToolUse");
            // ... and after a Bash call that failed past its commit (#402).
            handled.push("PostToolUseFailure");
        }
        let h = json(&format!("crates/secondo/plugins/{host}/hooks/hooks.json"));
        let events = h["hooks"].as_object().unwrap();
        assert_eq!(events.len(), handled.len(), "{host}");
        for (event, groups) in events {
            assert!(handled.contains(&event.as_str()), "{event}");
            for group in groups.as_array().unwrap() {
                if event == "PreToolUse" || event == "PostToolUseFailure" {
                    assert_eq!(group["matcher"], "Bash", "only Bash calls");
                }
                for hook in group["hooks"].as_array().unwrap() {
                    // `exec` keeps the hook a direct child of the host, which
                    // is how it finds its server.
                    assert_eq!(hook["command"], format!("exec secondo hook --host {host}"));
                    assert!(hook["timeout"].as_u64().unwrap() <= 5);
                    // Codex clamps a SessionEnd hook to 3 seconds and warns
                    // on every start when asked for more.
                    if host == "codex" && event == "SessionEnd" {
                        assert!(hook["timeout"].as_u64().unwrap() <= 3);
                    }
                }
            }
        }
    }
}

#[test]
fn both_plugins_ship_the_same_skill() {
    let a = text(&root().join("crates/secondo/plugins/claude/skills/secondo/SKILL.md"));
    let b = text(&root().join("crates/secondo/plugins/codex/skills/secondo/SKILL.md"));
    assert_eq!(
        a, b,
        "crates/secondo/plugins/*/skills/secondo/SKILL.md differ"
    );
    assert!(a.starts_with("---\nname: secondo\ndescription: "));
    let tools = tools();
    for word in a.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if word.starts_with("secondo_") {
            assert!(
                tools.iter().any(|t| t == word),
                "skill names unknown tool {word}"
            );
        }
    }
}

#[test]
fn both_plugins_validate_the_same_way() {
    let plugins = root().join("crates/secondo/plugins");
    let claude = text(&plugins.join("claude/commands/validate.md"));
    let codex = text(&plugins.join("codex/skills/secondo-validate/SKILL.md"));
    assert!(codex.starts_with("---\nname: secondo-validate\ndescription: "));
    let (_, a) = claude.split_once("\n---\n\n").unwrap();
    let (_, b) = codex.split_once("\n---\n\n# secondo validate\n\n").unwrap();
    assert_eq!(a, b, "the validate command and skill differ");
}

/// The shell block in the validate command, run as an agent runs it: the
/// Stop hook asks for a review, and the user's state is not touched.
#[cfg(unix)]
#[test]
fn the_validate_hook_check_gets_a_review_request() {
    let command = text(&root().join("crates/secondo/plugins/claude/commands/validate.md"));
    let (_, block) = command.split_once("   ```bash\n").unwrap();
    let (block, _) = block.split_once("   ```\n").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join("calc.py"), "def add(a, b):\n    return a + b\n").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "x",
        ],
    ] {
        let ok = Command::new("git")
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(&repo)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_COMMON_DIR")
            .status();
        assert!(ok.unwrap().success());
    }
    let bin_dir = Path::new(env!("CARGO_BIN_EXE_secondo")).parent().unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let run = |trigger: &str| {
        let config = dir.path().join("config.toml");
        std::fs::write(&config, format!("[review]\ntrigger = \"{trigger}\"\n")).unwrap();
        let out = Command::new("sh")
            .args(["-c", block])
            .env("PATH", &path)
            .env("REPO", &repo)
            .env("LINES_NEEDED", "20")
            .env("SECONDO_CONFIG", &config)
            .env("SECONDO_STATE_DIR", dir.path().join("user-state"))
            .env("CLAUDE_CONFIG_DIR", dir.path().join("claude-home"))
            .env("CODEX_HOME", dir.path().join("codex-home"))
            .env_remove("CLAUDE_PLUGIN_ROOT")
            .env_remove("PLUGIN_ROOT")
            .env("TMPDIR", dir.path())
            .env_remove("SECONDO_DEPTH")
            .env_remove("SECONDO_DISABLE")
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let out = run("auto");
    assert!(out.contains(r#""decision":"block""#), "{out}");
    assert!(out.contains("secondo_review"), "{out}");
    assert_eq!(run("manual"), "");
    // With no temporary directory it stops before it runs secondo. macOS's
    // mktemp falls back to another directory, so a stub stands in for it.
    let stub = dir.path().join("mktemp");
    std::fs::write(&stub, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let out = Command::new("sh")
        .args(["-c", block])
        .env("PATH", format!("{}:{path}", dir.path().display()))
        .env("REPO", &repo)
        .env("LINES_NEEDED", "20")
        .env("SECONDO_STATE_DIR", dir.path().join("user-state"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!dir.path().join("user-state").exists());
}

#[test]
fn slash_commands_call_real_tools_and_stay_visible_to_the_agent() {
    let tools = tools();
    let dir = root().join("crates/secondo/plugins/claude/commands");
    let mut n = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let text = text(&path);
        assert!(text.starts_with("---\ndescription: "), "{}", path.display());
        assert!(
            !text.contains("disable-model-invocation"),
            "{}",
            path.display()
        );
        let named: Vec<&str> = text
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|w| w.starts_with("secondo_"))
            .collect();
        // A command either calls a tool or runs a secondo CLI command.
        assert!(
            !named.is_empty() || text.contains("`secondo feedback`"),
            "{} names no tool",
            path.display()
        );
        for w in named {
            assert!(
                tools.iter().any(|t| t == w),
                "{}: unknown tool {w}",
                path.display()
            );
        }
        n += 1;
    }
    assert!(n >= 5);
}

#[test]
fn plugin_install_runs_the_host_cli() {
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join(format!(
        "secondo-fake-codex{}",
        std::env::consts::EXE_SUFFIX
    ));
    std::fs::copy(env!("CARGO_BIN_EXE_secondo"), &fake).unwrap();
    std::fs::write(dir.path().join("secondo-fake-codex.script"), "").unwrap();
    let out = bin()
        .args(["plugin", "install", "--host", "codex"])
        .env("SECONDO_CODEX_BIN", &fake)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("Wrote secondo's plugin files")
            && stdout.contains("plugin marketplace add ")
            && !stdout.contains("joshrotenberg/secondo"),
        "{stdout}"
    );
    assert!(stdout.contains("/hooks"), "{stdout}");
    let last = std::fs::read_to_string(dir.path().join("secondo-fake-codex.args")).unwrap();
    assert_eq!(
        last.lines().collect::<Vec<_>>(),
        ["plugin", "add", "secondo@secondo"]
    );

    let out = bin()
        .args(["plugin", "install", "--host", "other"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let snippet: Value = serde_json::from_str(&stdout[stdout.find('{').unwrap()..]).unwrap();
    assert_eq!(snippet["mcpServers"]["secondo"]["command"], "secondo");

    let out = bin()
        .args(["plugin", "install", "--host", "nope"])
        .output()
        .unwrap();
    assert!(!out.status.success());

    // --scope means nothing for a snippet, as for Codex.
    let out = bin()
        .args(["plugin", "install", "--host", "other", "--scope", "local"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--scope is for Claude Code"));

    // `all` with one host missing says it skipped it.
    let out = bin()
        .args(["plugin", "install", "--host", "all"])
        .env("SECONDO_CODEX_BIN", &fake)
        .env_remove("SECONDO_CLAUDE_BIN")
        .env("PATH", dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("Skipping claude: not found on PATH (or set SECONDO_CLAUDE_BIN)."),
        "{stdout}"
    );

    // A project scope would put this machine's path in shared settings.
    let out = bin()
        .args(["plugin", "install", "--host", "all", "--scope", "project"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--scope local"));

    // With a local scope, nothing is left to act on: a failure.
    let out = bin()
        .args(["plugin", "install", "--host", "all", "--scope", "local"])
        .env("SECONDO_CODEX_BIN", &fake)
        .env_remove("SECONDO_CLAUDE_BIN")
        .env("PATH", dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no host left to act on"));
}

#[test]
fn plugin_install_finishes_when_its_output_is_closed() {
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join(format!(
        "secondo-fake-codex{}",
        std::env::consts::EXE_SUFFIX
    ));
    std::fs::copy(env!("CARGO_BIN_EXE_secondo"), &fake).unwrap();
    std::fs::write(
        dir.path().join("secondo-fake-codex.script"),
        "printed by codex\n",
    )
    .unwrap();
    // `2>&1 | head -0`: both streams go to a pipe nobody reads.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = bin()
        .args(["plugin", "install", "--host", "codex"])
        .env("SECONDO_CODEX_BIN", &fake)
        .stdin(Stdio::null())
        .stdout(writer.try_clone().unwrap())
        .stderr(writer)
        .status()
        .unwrap();
    assert!(status.success(), "{status:?}");
    let last = std::fs::read_to_string(dir.path().join("secondo-fake-codex.args")).unwrap();
    assert_eq!(
        last.lines().collect::<Vec<_>>(),
        ["plugin", "add", "secondo@secondo"],
        "every step ran"
    );
}

#[test]
fn plugin_uninstall_all_hosts_and_scope() {
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join(format!(
        "secondo-fake-codex{}",
        std::env::consts::EXE_SUFFIX
    ));
    std::fs::copy(env!("CARGO_BIN_EXE_secondo"), &fake).unwrap();
    std::fs::write(dir.path().join("secondo-fake-codex.script"), "").unwrap();
    let secondo = |args: &[&str], env: &[(&str, &std::ffi::OsStr)]| {
        let mut c = bin();
        c.args(args)
            .env_remove("SECONDO_CLAUDE_BIN")
            .env_remove("SECONDO_CODEX_BIN")
            .env("CLAUDE_CONFIG_DIR", dir.path().join("claude-home"))
            .env("CODEX_HOME", dir.path().join("codex-home"))
            .stdin(Stdio::null());
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c.output().unwrap();
        (
            out.status.code(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };

    let fake_claude = dir.path().join(format!(
        "secondo-fake-claude{}",
        std::env::consts::EXE_SUFFIX
    ));
    std::fs::copy(env!("CARGO_BIN_EXE_secondo"), &fake_claude).unwrap();
    std::fs::write(dir.path().join("secondo-fake-claude.script"), "").unwrap();
    let codex_args = dir.path().join("secondo-fake-codex.args");
    let claude_args = dir.path().join("secondo-fake-claude.args");

    // Neither the plugin nor the marketplace in Codex: nothing runs.
    let (code, stdout, stderr) = secondo(
        &["plugin", "uninstall", "--host", "codex"],
        &[("SECONDO_CODEX_BIN", fake.as_os_str())],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stdout.contains("not installed in codex; nothing to remove"),
        "{stdout}"
    );
    assert!(!codex_args.exists(), "nothing ran: {stdout}");

    // Only the marketplace is left: it goes, and the output says so.
    let codex_home = dir.path().join("codex-home");
    std::fs::create_dir_all(&codex_home).unwrap();
    std::fs::write(
        codex_home.join("config.toml"),
        "[marketplaces.secondo]\nsource = \"joshrotenberg/secondo\"\n",
    )
    .unwrap();
    let (code, stdout, stderr) = secondo(
        &["plugin", "uninstall", "--host", "codex"],
        &[("SECONDO_CODEX_BIN", fake.as_os_str())],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stdout.contains("not installed in codex; removing the secondo marketplace it left"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("plugin remove secondo@secondo"),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(&codex_args)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["plugin", "marketplace", "remove", "secondo"]
    );
    std::fs::remove_file(&codex_args).unwrap();

    // Uninstall all: Claude Code is not found, Codex has no plugin.
    let empty = dir.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let (code, stdout, stderr) = secondo(
        &["plugin", "uninstall", "--host", "all"],
        &[
            ("PATH", empty.as_os_str()),
            ("SECONDO_CODEX_BIN", fake.as_os_str()),
        ],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("not installed in codex"), "{stdout}");
    // Claude Code is named only as skipped.
    assert!(
        stdout.contains("Skipping claude: not found on PATH"),
        "{stdout}"
    );
    assert!(!stdout.contains("claude plugin"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(&codex_args)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["plugin", "marketplace", "remove", "secondo"]
    );

    // Claude Code keeps the marketplace while another install uses it.
    let plugins = dir.path().join("claude-home").join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    let user_settings = dir.path().join("claude-home").join("settings.json");
    let declared = r#"{"extraKnownMarketplaces":{"secondo":{"source":{"source":"github","repo":"joshrotenberg/secondo"}}}}"#;
    std::fs::write(&user_settings, declared).unwrap();
    std::fs::write(
        plugins.join("installed_plugins.json"),
        r#"{"version":2,"plugins":{"secondo@secondo":[{"scope":"user"},{"scope":"project","projectPath":"/home/user/other"}]}}"#,
    )
    .unwrap();
    let (code, stdout, stderr) = secondo(
        &["plugin", "uninstall", "--host", "claude", "--scope", "user"],
        &[("SECONDO_CLAUDE_BIN", fake_claude.as_os_str())],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("Kept the secondo marketplace"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(&claude_args)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["plugin", "uninstall", "secondo@secondo", "--scope", "user"]
    );

    // Installed only in another project's scope: nothing to remove for the
    // user scope, and the marketplace stays.
    std::fs::remove_file(&claude_args).unwrap();
    std::fs::write(
        plugins.join("installed_plugins.json"),
        r#"{"version":2,"plugins":{"secondo@secondo":[{"scope":"project","projectPath":"/home/user/other"}]}}"#,
    )
    .unwrap();
    let (code, stdout, stderr) = secondo(
        &["plugin", "uninstall", "--host", "claude"],
        &[("SECONDO_CLAUDE_BIN", fake_claude.as_os_str())],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stdout.contains("not installed in claude's user scope"),
        "{stdout}"
    );
    assert!(stdout.contains("Kept the secondo marketplace"), "{stdout}");
    assert!(!claude_args.exists(), "nothing ran");

    // Uninstalling the project scope while a user install is left removes
    // the project's own declaration, which nothing else uses (#296).
    let proj = dir.path().join("proj");
    std::fs::create_dir_all(proj.join(".claude")).unwrap();
    std::fs::write(proj.join(".claude").join("settings.json"), declared).unwrap();
    std::fs::write(
        plugins.join("installed_plugins.json"),
        serde_json::json!({"version": 2, "plugins": {"secondo@secondo": [
            {"scope": "user"},
            {"scope": "project", "projectPath": proj}
        ]}})
        .to_string(),
    )
    .unwrap();
    let out = bin()
        .args([
            "plugin",
            "uninstall",
            "--host",
            "claude",
            "--scope",
            "project",
            "--dry-run",
        ])
        .current_dir(&proj)
        .env("CLAUDE_CONFIG_DIR", dir.path().join("claude-home"))
        .env_remove("SECONDO_CLAUDE_BIN")
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("$ claude plugin marketplace remove secondo --scope project\n"),
        "{stdout}"
    );
    assert!(!stdout.contains("--scope user"), "{stdout}");
    assert!(
        stdout.contains("Kept the secondo marketplace in Claude Code's user settings"),
        "{stdout}"
    );
    // Without a user declaration the project one is the last, and removing
    // it would drop the user install with it: it stays.
    std::fs::write(&user_settings, "{}").unwrap();
    let out = bin()
        .args([
            "plugin",
            "uninstall",
            "--host",
            "claude",
            "--scope",
            "project",
            "--dry-run",
        ])
        .current_dir(&proj)
        .env("CLAUDE_CONFIG_DIR", dir.path().join("claude-home"))
        .env_remove("SECONDO_CLAUDE_BIN")
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(!stdout.contains("marketplace remove"), "{stdout}");
    assert!(
        stdout.contains("Kept the secondo marketplace in claude's project scope"),
        "{stdout}"
    );
    std::fs::write(&user_settings, declared).unwrap();
    std::fs::remove_dir_all(proj.join(".claude")).unwrap();

    // Claude Code keeps the local settings at the repository root, also when
    // run from a subdirectory. The last install goes, so the local and user
    // declarations go.
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    // Fixture git, kept apart from the caller's repository, hooks and
    // signing.
    let git_in = |cwd: &std::path::Path, args: &[&std::ffi::OsStr]| {
        let ok = Command::new("git")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(cwd)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    git_in(&repo, &["init".as_ref(), "-q".as_ref()]);
    // On Windows Claude Code keeps them beside the project settings.
    let local_dir = if cfg!(windows) {
        repo.join("sub")
    } else {
        repo.clone()
    };
    std::fs::create_dir_all(local_dir.join(".claude")).unwrap();
    std::fs::write(
        local_dir.join(".claude").join("settings.local.json"),
        declared,
    )
    .unwrap();
    std::fs::write(
        plugins.join("installed_plugins.json"),
        serde_json::json!({"version": 2, "plugins": {"secondo@secondo": [
            {"scope": "local", "projectPath": repo}
        ]}})
        .to_string(),
    )
    .unwrap();
    let out = bin()
        .args([
            "plugin",
            "uninstall",
            "--host",
            "claude",
            "--scope",
            "local",
            "--dry-run",
        ])
        .current_dir(repo.join("sub"))
        .env("CLAUDE_CONFIG_DIR", dir.path().join("claude-home"))
        .env_remove("SECONDO_CLAUDE_BIN")
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("$ claude plugin marketplace remove secondo --scope local\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("$ claude plugin marketplace remove secondo --scope user\n"),
        "{stdout}"
    );
    // A repository rooted at the home directory keeps its local settings
    // in the current directory.
    #[cfg(unix)]
    {
        std::fs::remove_file(repo.join(".claude").join("settings.local.json")).unwrap();
        std::fs::create_dir_all(repo.join("sub").join(".claude")).unwrap();
        std::fs::write(
            repo.join("sub").join(".claude").join("settings.local.json"),
            declared,
        )
        .unwrap();
        let out = bin()
            .args([
                "plugin",
                "uninstall",
                "--host",
                "claude",
                "--scope",
                "local",
                "--dry-run",
            ])
            .current_dir(repo.join("sub"))
            .env("HOME", &repo)
            .env("CLAUDE_CONFIG_DIR", dir.path().join("claude-home"))
            .env_remove("SECONDO_CLAUDE_BIN")
            .output()
            .unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(
            stdout.contains("$ claude plugin marketplace remove secondo --scope local\n"),
            "{stdout}"
        );
        std::fs::remove_dir_all(repo.join("sub").join(".claude")).unwrap();
        std::fs::write(repo.join(".claude").join("settings.local.json"), declared).unwrap();
    }
    let dry = |cwd: &std::path::Path, args: &[&str]| {
        let out = bin()
            .args(["plugin", "uninstall", "--host", "claude", "--dry-run"])
            .args(args)
            .current_dir(cwd)
            .env("CLAUDE_CONFIG_DIR", dir.path().join("claude-home"))
            .env_remove("SECONDO_CLAUDE_BIN")
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };

    // From a linked worktree the local settings are the main checkout's.
    git_in(
        &repo,
        &["commit", "-q", "--allow-empty", "-m", "i"].map(std::ffi::OsStr::new),
    );
    let wt = dir.path().join("repo-wt");
    git_in(
        &repo,
        &[
            "worktree".as_ref(),
            "add".as_ref(),
            "-q".as_ref(),
            wt.as_os_str(),
        ],
    );
    let stdout = dry(&wt, &["--scope", "local"]);
    if cfg!(windows) {
        assert!(!stdout.contains("remove secondo --scope local"), "{stdout}");
    } else {
        assert!(
            stdout.contains("$ claude plugin marketplace remove secondo --scope local\n"),
            "{stdout}"
        );
    }

    // Another declaration of the workspace (here local) carries the other
    // installs, so the project one goes without a user declaration.
    std::fs::write(&user_settings, "{}").unwrap();
    std::fs::create_dir_all(repo.join(".claude")).unwrap();
    std::fs::write(repo.join(".claude").join("settings.json"), declared).unwrap();
    std::fs::write(repo.join(".claude").join("settings.local.json"), declared).unwrap();
    std::fs::write(
        plugins.join("installed_plugins.json"),
        serde_json::json!({"version": 2, "plugins": {"secondo@secondo": [
            {"scope": "project", "projectPath": repo},
            {"scope": "local", "projectPath": repo}
        ]}})
        .to_string(),
    )
    .unwrap();
    let stdout = dry(&repo, &["--scope", "project"]);
    assert!(
        stdout.contains("$ claude plugin marketplace remove secondo --scope project\n"),
        "{stdout}"
    );
    std::fs::remove_dir_all(repo.join(".claude")).unwrap();

    // The additionalMarketplaces alias counts as a declaration.
    std::fs::write(
        &user_settings,
        declared.replace("extraKnownMarketplaces", "additionalMarketplaces"),
    )
    .unwrap();
    std::fs::write(
        plugins.join("installed_plugins.json"),
        r#"{"version":2,"plugins":{}}"#,
    )
    .unwrap();
    let stdout = dry(&repo, &[]);
    assert!(
        stdout.contains("$ claude plugin marketplace remove secondo --scope user\n"),
        "{stdout}"
    );
    std::fs::write(&user_settings, declared).unwrap();

    // A project install applies in the project's subdirectories. It is the
    // last install, so the marketplace goes from the user scope too. The
    // subdirectory has no project declaration of its own.
    std::fs::write(
        plugins.join("known_marketplaces.json"),
        r#"{"secondo":{"source":{"source":"github","repo":"joshrotenberg/secondo"}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(
        plugins.join("installed_plugins.json"),
        serde_json::json!({"version": 2, "plugins": {"secondo@secondo": [
            {"scope": "project", "projectPath": proj}
        ]}})
        .to_string(),
    )
    .unwrap();
    let out = bin()
        .args([
            "plugin",
            "uninstall",
            "--host",
            "claude",
            "--scope",
            "project",
            "--dry-run",
        ])
        .current_dir(proj.join("src"))
        .env("CLAUDE_CONFIG_DIR", dir.path().join("claude-home"))
        .env_remove("SECONDO_CLAUDE_BIN")
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains("$ claude plugin uninstall secondo@secondo --scope project"),
        "{stdout}"
    );
    assert!(
        stdout.contains("$ claude plugin marketplace remove secondo --scope user\n"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("remove secondo --scope project"),
        "{stdout}"
    );

    // Unreadable install list: the marketplace stays, with a warning.
    std::fs::write(plugins.join("installed_plugins.json"), "{not json").unwrap();
    let (code, stdout, stderr) = secondo(
        &["plugin", "uninstall", "--host", "claude", "--dry-run"],
        &[],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stdout.contains("$ claude plugin uninstall secondo@secondo"),
        "{stdout}"
    );
    assert!(!stdout.contains("marketplace remove"), "{stdout}");
    assert!(stderr.contains("kept the secondo marketplace"), "{stderr}");

    // Claude Code with neither the plugin nor the marketplace: nothing runs.
    std::fs::write(
        plugins.join("installed_plugins.json"),
        r#"{"version":2,"plugins":{}}"#,
    )
    .unwrap();
    std::fs::remove_file(plugins.join("known_marketplaces.json")).unwrap();
    std::fs::remove_file(&user_settings).unwrap();
    let (code, stdout, stderr) = secondo(
        &["plugin", "uninstall", "--host", "claude"],
        &[("SECONDO_CLAUDE_BIN", fake_claude.as_os_str())],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stdout.contains("not installed in claude's user scope; nothing to remove"),
        "{stdout}"
    );
    assert!(!claude_args.exists(), "nothing ran: {stdout}");
    // Only a user-settings declaration is left: it goes.
    std::fs::write(
        dir.path().join("claude-home").join("settings.json"),
        r#"{"extraKnownMarketplaces":{"secondo":{"source":{"source":"github","repo":"joshrotenberg/secondo"}}}}"#,
    )
    .unwrap();
    let (code, stdout, stderr) = secondo(
        &["plugin", "uninstall", "--host", "claude"],
        &[("SECONDO_CLAUDE_BIN", fake_claude.as_os_str())],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stdout.contains("removing the secondo marketplace it left"),
        "{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(&claude_args)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            "plugin",
            "marketplace",
            "remove",
            "secondo",
            "--scope",
            "user"
        ]
    );

    // Installed in Codex: the plugin is removed, then the marketplace.
    std::fs::create_dir_all(dir.path().join("codex-home")).unwrap();
    std::fs::write(
        dir.path().join("codex-home").join("config.toml"),
        "[plugins.\"secondo@secondo\"]\nenabled = true\n[marketplaces.secondo]\nsource = \"x\"\n",
    )
    .unwrap();
    let (code, stdout, stderr) = secondo(
        &["plugin", "uninstall", "--host", "codex"],
        &[("SECONDO_CODEX_BIN", fake.as_os_str())],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("plugin remove secondo@secondo"), "{stdout}");
    let last = std::fs::read_to_string(&codex_args).unwrap();
    assert_eq!(
        last.lines().collect::<Vec<_>>(),
        ["plugin", "marketplace", "remove", "secondo"]
    );

    // Codex has no scope.
    let (code, _, stderr) = secondo(
        &["plugin", "install", "--host", "codex", "--scope", "project"],
        &[("SECONDO_CODEX_BIN", fake.as_os_str())],
    );
    assert_eq!(code, Some(2));
    assert!(stderr.contains("--scope is for Claude Code"), "{stderr}");

    // A dry run of all hosts shows both, with Claude's scope.
    let (code, stdout, _) = secondo(
        &[
            "plugin",
            "install",
            "--host",
            "all",
            "--scope",
            "local",
            "--dry-run",
        ],
        &[],
    );
    assert_eq!(code, Some(0));
    assert!(
        stdout.contains("$ claude plugin install secondo@secondo --scope local"),
        "{stdout}"
    );
    assert!(stdout.contains("Skipping codex"), "{stdout}");
    assert!(!stdout.contains("$ codex"), "{stdout}");
    let (code, stdout, _) = secondo(&["plugin", "install", "--host", "all", "--dry-run"], &[]);
    assert_eq!(code, Some(0));
    assert!(
        stdout.contains("$ claude plugin install secondo@secondo\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("$ codex plugin add secondo@secondo\n"),
        "{stdout}"
    );

    // A missing host program is named before anything runs.
    let (code, stdout, stderr) = secondo(
        &["plugin", "install", "--host", "claude"],
        &[("PATH", empty.as_os_str())],
    );
    assert_eq!(code, Some(1));
    assert!(stderr.contains("`claude` is not on PATH"), "{stderr}");
    assert!(!stdout.contains('$'), "{stdout}");
    let missing = dir.path().join("nope");
    let (code, _, stderr) = secondo(
        &["plugin", "uninstall", "--host", "codex"],
        &[("SECONDO_CODEX_BIN", missing.as_os_str())],
    );
    assert_eq!(code, Some(1));
    assert!(stderr.contains("SECONDO_CODEX_BIN is set to"), "{stderr}");

    // All hosts with none installed fails; with one, only that one runs.
    let (code, _, stderr) = secondo(
        &["plugin", "install", "--host", "all"],
        &[("PATH", empty.as_os_str())],
    );
    assert_eq!(code, Some(1));
    assert!(stderr.contains("neither"), "{stderr}");
    let (code, stdout, stderr) = secondo(
        &["plugin", "install", "--host", "all"],
        &[
            ("PATH", empty.as_os_str()),
            ("SECONDO_CODEX_BIN", fake.as_os_str()),
        ],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("plugin add secondo@secondo"), "{stdout}");
    assert!(
        !stdout.contains("plugin install secondo@secondo"),
        "{stdout}"
    );
}

#[test]
fn plugin_install_writes_a_local_marketplace_and_uninstall_removes_it() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let codex_home = dir.path().join("codex-home");
    let claude_home = dir.path().join("claude-home");
    let mut fakes = Vec::new();
    for host in ["codex", "claude"] {
        let fake = dir.path().join(format!(
            "secondo-fake-{host}{}",
            std::env::consts::EXE_SUFFIX
        ));
        std::fs::copy(env!("CARGO_BIN_EXE_secondo"), &fake).unwrap();
        std::fs::write(dir.path().join(format!("secondo-fake-{host}.script")), "").unwrap();
        fakes.push(fake);
    }
    let run = |args: &[&str]| {
        let out = bin()
            .args(args)
            .env("SECONDO_STATE_DIR", &state)
            .env("CODEX_HOME", &codex_home)
            .env("CLAUDE_CONFIG_DIR", &claude_home)
            .env("SECONDO_CODEX_BIN", &fakes[0])
            .env("SECONDO_CLAUDE_BIN", &fakes[1])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let managed = state.join("plugin");

    // A marketplace with options it could not restore is left to the user.
    std::fs::create_dir_all(&codex_home).unwrap();
    std::fs::write(
        codex_home.join("config.toml"),
        "[marketplaces.secondo]\nsource_type = \"git\"\nsource = \"https://github.com/joshrotenberg/secondo.git\"\nref = \"v0.1.0\"\n",
    )
    .unwrap();
    let out = bin()
        .args(["plugin", "install", "--host", "codex"])
        .env("SECONDO_STATE_DIR", &state)
        .env("CODEX_HOME", &codex_home)
        .env("SECONDO_CODEX_BIN", &fakes[0])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("has options"), "{stderr}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("$ "));

    // Codex has the GitHub marketplace: it is removed before the local one
    // is added.
    std::fs::write(
        codex_home.join("config.toml"),
        "[marketplaces.secondo]\nsource_type = \"git\"\nsource = \"https://github.com/joshrotenberg/secondo.git\"\n",
    )
    .unwrap();
    let stdout = run(&["plugin", "install", "--host", "codex"]);
    let steps: Vec<&str> = stdout.lines().filter(|l| l.starts_with("$ ")).collect();
    assert_eq!(steps.len(), 3, "{stdout}");
    assert!(
        steps[0].ends_with("plugin marketplace remove secondo"),
        "{stdout}"
    );
    // The path is printed shell-quoted where it needs it (Windows, spaces).
    assert!(steps[1].contains("plugin marketplace add "), "{stdout}");
    assert!(
        steps[1]
            .trim_end_matches('\'')
            .ends_with(&managed.display().to_string()),
        "{stdout}"
    );
    assert!(steps[2].ends_with("plugin add secondo@secondo"), "{stdout}");
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(managed.join("plugins/codex/.codex-plugin/plugin.json")).unwrap(),
    )
    .unwrap();
    let version = manifest["version"].as_str().unwrap();
    assert!(
        version.starts_with(concat!(env!("CARGO_PKG_VERSION"), "+")),
        "{version}"
    );
    assert!(managed.join(".claude-plugin/marketplace.json").is_file());

    // Codex now registers the directory (the fake does not write config):
    // a Claude uninstall keeps the files.
    std::fs::write(
        codex_home.join("config.toml"),
        format!(
            "[marketplaces.secondo]\nsource_type = \"local\"\nsource = {:?}\n",
            managed.display().to_string()
        ),
    )
    .unwrap();
    let stdout = run(&["plugin", "install", "--host", "codex"]);
    assert!(!stdout.contains("marketplace remove"), "{stdout}");
    let stdout = run(&["plugin", "uninstall", "--host", "claude"]);
    assert!(stdout.contains("Kept the plugin files"), "{stdout}");
    assert!(managed.join(".secondo-plugin.json").is_file());

    // Once no host registers it, uninstall removes the directory.
    std::fs::write(codex_home.join("config.toml"), "").unwrap();
    let stdout = run(&["plugin", "uninstall", "--host", "codex"]);
    assert!(stdout.contains("Removed the plugin files"), "{stdout}");
    assert!(!managed.exists());

    // A dry run writes nothing.
    let stdout = run(&["plugin", "install", "--host", "all", "--dry-run"]);
    assert!(
        stdout.contains("Would write secondo's plugin files"),
        "{stdout}"
    );
    assert!(!managed.exists());
}
