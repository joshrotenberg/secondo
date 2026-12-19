//! Probe against fake CLIs: shell scripts on Unix, batch files on Windows.
//! The fakes print output recorded from the pinned CLI versions.

use std::path::{Path, PathBuf};

use secondo_backends::{AuthState, BackendKind, ProbeConfig, VersionStatus, probe};

/// Held by each test from writing its fake until the probe is done. On
/// Linux, another test thread that forks while a fake's write descriptor is
/// open keeps a copy until its child execs, and exec of the fake then fails
/// with ETXTBSY ("text file busy"). Tests in other binaries are other
/// processes and cannot hold this binary's descriptors.
static FAKES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(unix)]
fn write_fake(
    dir: &Path,
    name: &str,
    version: &str,
    status_args: &str,
    status: &str,
    status_code: i32,
) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo '{version}'; exit 0; fi\n\
         if [ \"$*\" = \"{status_args}\" ]; then echo '{status}'; exit {status_code}; fi\n\
         echo \"unexpected arguments: $*\" >&2\n\
         exit 2\n"
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(windows)]
fn write_fake(
    dir: &Path,
    name: &str,
    version: &str,
    status_args: &str,
    status: &str,
    status_code: i32,
) -> PathBuf {
    let path = dir.join(format!("{name}.cmd"));
    let first = status_args.split(' ').next().unwrap();
    let script = format!(
        "@echo off\r\n\
         if \"%~1\"==\"--version\" goto version\r\n\
         if \"%~1\"==\"{first}\" goto status\r\n\
         echo unexpected arguments: %* 1>&2\r\n\
         exit /b 2\r\n\
         :version\r\n\
         echo {version}\r\n\
         exit /b 0\r\n\
         :status\r\n\
         echo {status}\r\n\
         exit /b {status_code}\r\n"
    );
    std::fs::write(&path, script).unwrap();
    path
}

#[tokio::test]
async fn claude_fake_signed_in() {
    let _fakes = FAKES.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let bin = write_fake(
        dir.path(),
        "claude",
        "2.1.353 (Claude Code)",
        "auth status --json",
        r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","email":"someone@example.com"}"#,
        0,
    );
    let config = ProbeConfig {
        claude_bin: Some(bin),
        ..ProbeConfig::default()
    };
    let p = probe(BackendKind::Claude, &config).await;
    assert!(p.installed, "{p:?}");
    assert_eq!(p.version.as_deref(), Some("2.1.353"));
    assert_eq!(p.version_status, VersionStatus::Tested);
    assert_eq!(p.auth.state, AuthState::SignedIn, "{p:?}");
    assert_eq!(p.auth.method.as_deref(), Some("claude.ai"));
    assert!(p.problems.is_empty(), "{:?}", p.problems);
    assert!(p.is_usable());
    let json = serde_json::to_string(&p).unwrap();
    assert!(!json.contains("example.com"));
}

#[tokio::test]
async fn codex_fake_stored_login_rejected() {
    let _fakes = FAKES.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("codex-home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(
        home.join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{}}"#,
    )
    .unwrap();
    let bin = write_fake(
        dir.path(),
        "codex",
        "codex-cli 0.178.0",
        "login status",
        "Not logged in",
        1,
    );
    let config = ProbeConfig {
        codex_bin: Some(bin),
        codex_home: Some(home),
        ..ProbeConfig::default()
    };
    let p = probe(BackendKind::Codex, &config).await;
    assert!(p.installed, "{p:?}");
    assert_eq!(p.version.as_deref(), Some("0.178.0"));
    assert_eq!(p.version_status, VersionStatus::Untested);
    // An API key variable in the test environment takes precedence over the
    // stored login, and the probe then never runs `codex login status`.
    let env_key = ["OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()));
    if env_key {
        assert_eq!(p.auth.state, AuthState::Configured, "{p:?}");
    } else {
        assert_eq!(p.auth.state, AuthState::SignedOut, "{p:?}");
        assert_eq!(p.auth.detail.as_deref(), Some("Not logged in"));
        assert_eq!(p.next_step.as_deref(), Some("codex login"));
    }
}

#[tokio::test]
async fn unreadable_version_is_a_problem_not_a_failure() {
    let _fakes = FAKES.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let bin = write_fake(
        dir.path(),
        "claude",
        "Claude Code",
        "auth status --json",
        r#"{"loggedIn":false}"#,
        1,
    );
    let config = ProbeConfig {
        claude_bin: Some(bin),
        ..ProbeConfig::default()
    };
    let p = probe(BackendKind::Claude, &config).await;
    assert!(p.installed);
    assert_eq!(p.version, None);
    assert_eq!(p.version_status, VersionStatus::Unknown);
    assert_eq!(p.auth.state, AuthState::SignedOut);
    assert!(
        p.problems.iter().any(|m| m.contains("version")),
        "{:?}",
        p.problems
    );
}
