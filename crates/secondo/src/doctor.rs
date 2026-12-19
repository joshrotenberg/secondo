//! `secondo doctor`: the backend probe as text for people.

use std::fmt::Write as _;

use secondo_backends::{AuthState, Probe, VersionStatus};

/// Render probes as a short report.
pub fn render(probes: &[Probe]) -> String {
    let mut out = String::new();
    for p in probes {
        let name = p.backend.program();
        if !p.installed {
            let _ = writeln!(out, "{name}: not installed");
        } else {
            let version = match (&p.version, p.version_status) {
                (Some(v), VersionStatus::Tested) => format!("{v} (tested)"),
                (Some(v), _) => format!("{v} (untested; tested with {})", p.tested_version),
                (None, _) => "version unknown".to_string(),
            };
            let auth = match p.auth.state {
                AuthState::SignedIn => "signed in",
                AuthState::Configured => "API key set",
                AuthState::SignedOut => "signed out",
                AuthState::Unknown => "sign-in unknown",
            };
            let method = p
                .auth
                .method
                .as_deref()
                .map(|m| format!(" ({m})"))
                .unwrap_or_default();
            let _ = writeln!(out, "{name}: {version}, {auth}{method}");
            if let Some(path) = &p.path {
                let _ = writeln!(out, "  path: {path}");
            }
            if let Some(detail) = &p.auth.detail {
                let _ = writeln!(out, "  {detail}");
            }
        }
        for problem in &p.problems {
            let _ = writeln!(out, "  problem: {problem}");
        }
        if let Some(next) = &p.next_step {
            let _ = writeln!(out, "  next: {next}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use secondo_backends::{Auth, BackendKind};

    #[test]
    fn renders_installed_and_missing() {
        let probes = vec![
            Probe {
                backend: BackendKind::Claude,
                installed: true,
                path: Some("/usr/local/bin/claude".into()),
                version: Some("2.1.353".into()),
                version_status: VersionStatus::Tested,
                tested_version: "2.1.353".into(),
                auth: Auth {
                    state: AuthState::SignedIn,
                    method: Some("claude.ai".into()),
                    detail: None,
                },
                problems: vec![],
                next_step: None,
            },
            Probe {
                backend: BackendKind::Codex,
                installed: false,
                path: None,
                version: None,
                version_status: VersionStatus::Unknown,
                tested_version: "0.177.4".into(),
                auth: Auth {
                    state: AuthState::Unknown,
                    method: None,
                    detail: None,
                },
                problems: vec!["`codex` was not found on PATH".into()],
                next_step: Some("install Codex CLI".into()),
            },
        ];
        let text = render(&probes);
        assert_eq!(
            text,
            "claude: 2.1.353 (tested), signed in (claude.ai)\n  \
             path: /usr/local/bin/claude\n\
             codex: not installed\n  \
             problem: `codex` was not found on PATH\n  \
             next: install Codex CLI\n"
        );
    }
}
