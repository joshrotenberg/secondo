//! The command line: help, errors and the hook's exit code.

use std::io::Write as _;
use std::process::{Command, Stdio};

fn secondo(args: &[&str]) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_secondo"))
        .args(args)
        .env("SECONDO_STATE_DIR", dir.path())
        .env_remove("SECONDO_DEPTH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(b"{}");
    child.wait_with_output().unwrap()
}

#[test]
fn help_lists_the_commands() {
    let out = secondo(&["--help"]);
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    for cmd in ["serve", "hook", "plugin", "doctor", "version"] {
        assert!(text.contains(cmd), "{text}");
    }
    let out = secondo(&["plugin", "install", "--help"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("--dry-run")
            && text.contains("other")
            && text.contains("all")
            && text.contains("--scope"),
        "{text}"
    );
    let out = secondo(&["plugin", "--help"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("uninstall"), "{text}");
}

#[test]
fn version_prints_the_crate_version() {
    for args in [&["version"][..], &["--version"][..]] {
        let out = secondo(args);
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
    }
}

#[test]
fn bad_arguments_fail_and_name_the_problem() {
    let out = secondo(&["plugin", "install", "--host", "nope"]);
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("invalid value 'nope'"), "{err}");

    let out = secondo(&["nope"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn a_bad_hook_invocation_exits_0_with_no_output() {
    for args in [
        &["hook", "--host", "nope"][..],
        &["hook", "--bogus"][..],
        &["hook", "extra"][..],
    ] {
        let out = secondo(args);
        assert!(out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{args:?}");
    }
}

#[test]
fn doctor_rejects_a_relative_state_dir() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_secondo"))
        .arg("doctor")
        .current_dir(dir.path())
        .env("SECONDO_STATE_DIR", "relstate")
        .env("HOME", dir.path())
        .env("SECONDO_CLAUDE_BIN", dir.path().join("no-claude"))
        .env("SECONDO_CODEX_BIN", dir.path().join("no-codex"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("problem: SECONDO_STATE_DIR must be an absolute path, not relstate"),
        "{text}"
    );
    assert!(!dir.path().join("relstate").exists());
}

/// Run `secondo doctor` with a fake `claude` that reports `logged_in`, and
/// `codex` set to `codex_bin`. Returns the exit code.
#[cfg(unix)]
fn doctor_with_fake_claude(logged_in: bool, codex_bin: &str) -> Option<i32> {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let claude = dir.path().join("claude");
    let (json, code) = if logged_in {
        (r#"{"loggedIn":true,"authMethod":"claude.ai"}"#, 0)
    } else {
        (r#"{"loggedIn":false}"#, 1)
    };
    std::fs::write(
        &claude,
        format!(
            "#!/bin/sh\ncase \"$1\" in --version) echo \"2.1.353 (Claude Code)\";; \
             auth) echo '{json}'; exit {code};; esac\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let state = dir.path().join("state");
    let out = Command::new(env!("CARGO_BIN_EXE_secondo"))
        .arg("doctor")
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("CODEX_HOME", dir.path().join("codex-home"))
        .env("CLAUDE_CONFIG_DIR", dir.path().join("claude-home"))
        .env("SECONDO_STATE_DIR", &state)
        .env("SECONDO_CLAUDE_BIN", &claude)
        .env("SECONDO_CODEX_BIN", codex_bin)
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("CODEX_API_KEY")
        .output()
        .unwrap();
    out.status.code()
}

#[cfg(unix)]
#[test]
fn doctor_fails_when_no_backend_can_run_a_job() {
    // Signed out, and codex missing (no override).
    assert_eq!(doctor_with_fake_claude(false, ""), Some(1));
    // Signed in, but SECONDO_CODEX_BIN points nowhere.
    assert_eq!(doctor_with_fake_claude(true, "/nonexistent/codex"), Some(1));
}

#[test]
fn hook_help_prints_help() {
    for flag in ["--help", "-h"] {
        let out = secondo(&["hook", flag]);
        assert!(out.status.success(), "{flag}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(
            text.contains("Usage: secondo") && text.contains(" hook [OPTIONS]"),
            "{flag}: {text}"
        );
    }
}

#[test]
fn doctor_exits_quietly_when_stdout_is_closed() {
    let dir = tempfile::tempdir().unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = Command::new(env!("CARGO_BIN_EXE_secondo"))
        .arg("doctor")
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("CODEX_HOME", dir.path().join("codex-home"))
        .env("CLAUDE_CONFIG_DIR", dir.path().join("claude-home"))
        .env("SECONDO_STATE_DIR", dir.path().join("state"))
        .env("SECONDO_CLAUDE_BIN", dir.path().join("no-claude"))
        .env("SECONDO_CODEX_BIN", dir.path().join("no-codex"))
        .stdout(writer)
        .stderr(std::process::Stdio::piped())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    // The doctor's own status: no backend can run here.
    assert_eq!(out.status.code(), Some(1), "{stderr}");
}
