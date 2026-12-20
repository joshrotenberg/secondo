//! The free backend check: installed, version, sign-in.
//!
//! A probe runs only each CLI's `--version` and its own status command. It
//! never starts a model. It reports what it found and never decides on its
//! own that a later call would fail: a real call reports `backend_signed_out`
//! with the CLI's message if it comes to that.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::run::{self, Located};
use crate::{claude, codex};

/// A backend CLI secondo can drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    /// Claude Code (`claude`).
    Claude,
    /// Codex CLI (`codex`).
    Codex,
}

impl BackendKind {
    /// Every backend, in the order they are reported.
    pub const ALL: [BackendKind; 2] = [BackendKind::Claude, BackendKind::Codex];

    /// The executable name looked up on `PATH`.
    pub fn program(self) -> &'static str {
        match self {
            BackendKind::Claude => "claude",
            BackendKind::Codex => "codex",
        }
    }

    /// The environment variable that overrides the executable path.
    pub fn override_var(self) -> &'static str {
        match self {
            BackendKind::Claude => "SECONDO_CLAUDE_BIN",
            BackendKind::Codex => "SECONDO_CODEX_BIN",
        }
    }

    /// The CLI version secondo's recorded fixtures come from.
    pub fn tested_version(self) -> &'static str {
        match self {
            BackendKind::Claude => "2.1.353",
            BackendKind::Codex => "0.177.4",
        }
    }

    /// The oldest CLI version secondo works with, and why. Claude Code 2.1.83
    /// added `sandbox.failIfUnavailable`; an older release ignores it and
    /// runs delegate Bash unsandboxed where the sandbox cannot start.
    pub fn minimum_version(self) -> Option<(&'static str, &'static str)> {
        match self {
            BackendKind::Claude => Some((
                "2.1.83",
                "the first release that refuses to run Bash when its sandbox cannot start",
            )),
            BackendKind::Codex => None,
        }
    }

    /// Whether secondo relies on this backend's own sandbox for delegate
    /// work on this platform, and so needs `minimum_version`.
    pub fn sandbox_needs_minimum(self) -> bool {
        match self {
            BackendKind::Claude => crate::ask::CLAUDE_SANDBOX_AVAILABLE,
            BackendKind::Codex => false,
        }
    }

    /// What the user runs to update the CLI.
    pub fn update_hint(self) -> &'static str {
        match self {
            BackendKind::Claude => "claude update",
            BackendKind::Codex => "npm install -g @openai/codex",
        }
    }

    /// Whether `version` is older than the minimum. `None` when there is no
    /// minimum or the version cannot be compared. A pre-release of the
    /// minimum (`2.1.83-rc.1`) is older than it, as in semver.
    pub fn below_minimum(self, version: &str) -> Option<bool> {
        let (min, _) = self.minimum_version()?;
        let (have, want) = (parse_triple(version)?, parse_triple(min)?);
        // Build metadata (`+...`) does not order versions; drop it first.
        let prerelease = version
            .trim()
            .split('+')
            .next()
            .unwrap_or_default()
            .split_once('-')
            .is_some_and(|(core, _)| parse_triple(core) == Some(have));
        Some(have < want || (have == want && prerelease))
    }

    /// The problem to report for a version below the minimum.
    pub fn too_old_message(self, version: &str) -> Option<String> {
        let (min, why) = self.minimum_version()?;
        (self.below_minimum(version) == Some(true)).then(|| {
            format!(
                "{} {version} is older than {min}, {why}; run `{}`",
                self.program(),
                self.update_hint()
            )
        })
    }

    /// What the user runs to install the CLI.
    pub fn install_hint(self) -> &'static str {
        match self {
            BackendKind::Claude => "install Claude Code: https://code.claude.com/docs/en/setup",
            BackendKind::Codex => "install Codex CLI: npm install -g @openai/codex",
        }
    }

    /// What the user runs to sign in.
    pub fn login_hint(self) -> &'static str {
        match self {
            BackendKind::Claude => "claude auth login",
            BackendKind::Codex => "codex login",
        }
    }
}

/// Inputs to a probe that come from the environment. Tests build one by hand
/// so that a probe never touches the real user setup.
#[derive(Debug, Clone, Default)]
pub struct ProbeConfig {
    /// Path to use for `claude` instead of searching `PATH`.
    pub claude_bin: Option<PathBuf>,
    /// Path to use for `codex` instead of searching `PATH`.
    pub codex_bin: Option<PathBuf>,
    /// `CODEX_HOME` to read Codex's stored login from. `None` uses the
    /// process environment, defaulting to `~/.codex`.
    pub codex_home: Option<PathBuf>,
    /// Whether `ANTHROPIC_API_KEY` is set. Only presence is recorded.
    pub anthropic_api_key_set: bool,
}

impl ProbeConfig {
    /// Read the overrides from the process environment.
    pub fn from_env() -> Self {
        let path_var = |name: &str| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        ProbeConfig {
            claude_bin: path_var(BackendKind::Claude.override_var()),
            codex_bin: path_var(BackendKind::Codex.override_var()),
            codex_home: None,
            anthropic_api_key_set: std::env::var("ANTHROPIC_API_KEY")
                .is_ok_and(|v| !v.trim().is_empty()),
        }
    }

    fn override_for(&self, kind: BackendKind) -> Option<&std::path::Path> {
        match kind {
            BackendKind::Claude => self.claude_bin.as_deref(),
            BackendKind::Codex => self.codex_bin.as_deref(),
        }
    }
}

/// What a probe found for one backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Probe {
    /// Which backend.
    pub backend: BackendKind,
    /// Whether the executable was found.
    pub installed: bool,
    /// The executable that was found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The CLI's version, from `--version`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Whether `version` is the one secondo's fixtures were recorded with.
    pub version_status: VersionStatus,
    /// The version secondo's fixtures were recorded with.
    pub tested_version: String,
    /// Sign-in state as the CLI reports it.
    pub auth: Auth,
    /// Anything that went wrong while probing, as short messages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
    /// What to do next, when something is missing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

impl Probe {
    /// Installed, but `secondo_delegate` will refuse sandboxed work on it
    /// here: its version is below the minimum, or could not be read or
    /// compared.
    pub fn blocks_sandboxed_delegate(&self) -> bool {
        self.installed
            && self.backend.minimum_version().is_some()
            && self.backend.sandbox_needs_minimum()
            && self
                .version
                .as_deref()
                .and_then(|v| self.backend.below_minimum(v))
                != Some(false)
    }

    /// Installed and signed in or configured with an API key.
    pub fn is_usable(&self) -> bool {
        self.installed && matches!(self.auth.state, AuthState::SignedIn | AuthState::Configured)
    }
}

/// How `version` compares with the tested version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VersionStatus {
    /// The same version the fixtures were recorded with.
    Tested,
    /// A different version. It may work; it has not been checked.
    Untested,
    /// No version could be read.
    Unknown,
    /// Older than the minimum secondo needs (`BackendKind::minimum_version`).
    TooOld,
}

/// The leading `major.minor.patch` of a version string.
pub(crate) fn parse_triple(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version
        .trim()
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty())
        .map(|p| p.parse::<u64>().ok());
    Some((
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
    ))
}

/// Read a backend's version from `--version`.
pub async fn read_version(kind: BackendKind, path: &std::path::Path) -> Result<String, String> {
    run::run(path, &["--version"], &[], run::PROBE_TIMEOUT)
        .await
        .and_then(|out| {
            run::parse_version(&out.stdout).ok_or_else(|| {
                format!(
                    "could not read a version from `{} --version`",
                    kind.program()
                )
            })
        })
}

/// Sign-in state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Auth {
    /// The state.
    pub state: AuthState,
    /// How the CLI authenticates, such as `claude.ai`, `chatgpt` or the name
    /// of an API key variable. Never a credential.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// The CLI's own message, when it explains the state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Auth {
    pub(crate) fn new(state: AuthState) -> Self {
        Auth {
            state,
            method: None,
            detail: None,
        }
    }

    pub(crate) fn method(mut self, method: impl Into<String>) -> Self {
        self.method = Some(method.into());
        self
    }

    pub(crate) fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// Sign-in states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuthState {
    /// The CLI reports a valid stored login.
    SignedIn,
    /// An API key variable is set. Whether it works is known only after a
    /// call.
    Configured,
    /// The CLI reports no login.
    SignedOut,
    /// Could not tell, for example because the CLI is missing or its status
    /// command failed.
    Unknown,
}

/// The executable for a backend, without running it. The error is a short
/// message with what to do.
pub fn executable(kind: BackendKind, config: &ProbeConfig) -> Result<PathBuf, String> {
    match run::locate(kind.program(), config.override_for(kind)) {
        Located::Found(path) => Ok(path),
        Located::OverrideMissing(path) => Err(format!(
            "{} is set to {}, which is not a file",
            kind.override_var(),
            path.display()
        )),
        Located::NotFound => Err(format!(
            "`{}` was not found on PATH; {}",
            kind.program(),
            kind.install_hint()
        )),
    }
}

/// Probe every backend, concurrently.
pub async fn probe_all(config: &ProbeConfig) -> Vec<Probe> {
    let (claude, codex) = tokio::join!(
        crate::backend(BackendKind::Claude).probe(config),
        crate::backend(BackendKind::Codex).probe(config)
    );
    vec![claude, codex]
}

/// Probe one backend.
pub async fn probe(kind: BackendKind, config: &ProbeConfig) -> Probe {
    let mut probe = Probe {
        backend: kind,
        installed: false,
        path: None,
        version: None,
        version_status: VersionStatus::Unknown,
        tested_version: kind.tested_version().to_string(),
        auth: Auth::new(AuthState::Unknown),
        problems: Vec::new(),
        next_step: None,
    };

    let path = match run::locate(kind.program(), config.override_for(kind)) {
        Located::Found(path) => path,
        Located::OverrideMissing(path) => {
            probe.problems.push(format!(
                "{} is set to {}, which is not a file",
                kind.override_var(),
                path.display()
            ));
            probe.next_step = Some(format!(
                "point {} at the {} executable, or unset it",
                kind.override_var(),
                kind.program()
            ));
            return probe;
        }
        Located::NotFound => {
            probe
                .problems
                .push(format!("`{}` was not found on PATH", kind.program()));
            probe.next_step = Some(kind.install_hint().to_string());
            return probe;
        }
    };
    probe.installed = true;
    probe.path = Some(path.display().to_string());

    let version = read_version(kind, &path);
    let auth = async {
        match kind {
            BackendKind::Claude => claude::auth(&path, config).await,
            BackendKind::Codex => codex::auth(&path, config).await,
        }
    };
    let (version, (auth, auth_problem)) = tokio::join!(version, auth);

    match version {
        Ok(version) => {
            probe.version_status = if let Some(problem) = kind.too_old_message(&version) {
                probe.problems.push(problem);
                probe.next_step = Some(kind.update_hint().to_string());
                VersionStatus::TooOld
            } else if kind.minimum_version().is_some() && kind.below_minimum(&version).is_none() {
                probe.problems.push(format!(
                    "could not compare {} version {version:?} with the minimum {}",
                    kind.program(),
                    kind.minimum_version().map(|(m, _)| m).unwrap_or_default()
                ));
                VersionStatus::Unknown
            } else if version == kind.tested_version() {
                VersionStatus::Tested
            } else {
                VersionStatus::Untested
            };
            probe.version = Some(version);
        }
        Err(problem) => probe.problems.push(problem),
    }
    probe.problems.extend(auth_problem);
    if auth.state == AuthState::SignedOut && probe.next_step.is_none() {
        probe.next_step = Some(kind.login_hint().to_string());
    }
    probe.auth = auth;
    probe
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_below_the_minimum_are_too_old() {
        let claude = BackendKind::Claude;
        assert_eq!(claude.below_minimum("2.1.82"), Some(true));
        assert_eq!(claude.below_minimum("2.0.999"), Some(true));
        assert_eq!(claude.below_minimum("2.1.83"), Some(false));
        assert_eq!(claude.below_minimum("2.1.83-rc.1"), Some(true));
        assert_eq!(claude.below_minimum("2.1.83+build-5"), Some(false));
        assert_eq!(claude.below_minimum("2.1.84-rc.1"), Some(false));
        assert_eq!(claude.below_minimum("2.1.353"), Some(false));
        assert_eq!(claude.below_minimum("3.0"), Some(false));
        assert_eq!(claude.below_minimum("unknown"), None);
        assert_eq!(BackendKind::Codex.below_minimum("0.0.1"), None);
        let message = claude.too_old_message("2.1.82").unwrap();
        assert!(
            message.contains("2.1.83") && message.contains("claude update"),
            "{message}"
        );
        assert!(claude.too_old_message("2.1.83").is_none());
    }

    fn config_with_missing_bins() -> (tempfile::TempDir, ProbeConfig) {
        let dir = tempfile::tempdir().unwrap();
        let config = ProbeConfig {
            claude_bin: Some(dir.path().join("claude-missing")),
            codex_bin: Some(dir.path().join("codex-missing")),
            codex_home: Some(dir.path().join("codex-home")),
            anthropic_api_key_set: false,
        };
        (dir, config)
    }

    #[tokio::test]
    async fn missing_override_reports_not_installed() {
        let (_dir, config) = config_with_missing_bins();
        let probes = probe_all(&config).await;
        assert_eq!(probes.len(), 2);
        for p in probes {
            assert!(!p.installed);
            assert!(!p.is_usable());
            assert_eq!(p.auth.state, AuthState::Unknown);
            assert_eq!(p.version_status, VersionStatus::Unknown);
            assert!(p.problems[0].contains(p.backend.override_var()));
            assert!(p.next_step.is_some());
        }
    }

    #[test]
    fn serializes_lowercase_names_and_skips_empty_fields() {
        let p = Probe {
            backend: BackendKind::Codex,
            installed: false,
            path: None,
            version: None,
            version_status: VersionStatus::Unknown,
            tested_version: "0.177.4".into(),
            auth: Auth::new(AuthState::Unknown),
            problems: vec![],
            next_step: None,
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["backend"], "codex");
        assert_eq!(v["auth"]["state"], "unknown");
        assert!(v.get("path").is_none());
        assert!(v.get("problems").is_none());
    }
}
