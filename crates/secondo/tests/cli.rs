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
        text.contains("--dry-run") && text.contains("other"),
        "{text}"
    );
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
