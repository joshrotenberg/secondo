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
                (Some(v), VersionStatus::TooOld) => format!(
                    "{v} (too old: secondo needs {} or later)",
                    p.backend.minimum_version().map(|(m, _)| m).unwrap_or("?")
                ),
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

/// How a call that names no backend picks one, from each host.
pub async fn render_selection(
    config: &crate::config::Config,
    probe: &secondo_backends::ProbeConfig,
) -> String {
    let mut out = String::from("selection:\n");
    let names = |b: &[secondo_backends::BackendKind]| {
        b.iter().map(|k| k.program()).collect::<Vec<_>>().join(", ")
    };
    match config.backends() {
        Some(b) => {
            let _ = writeln!(
                out,
                "  allowed: {} (backends in {})",
                names(&b),
                config.backends_source()
            );
        }
        None => out.push_str("  allowed: every backend\n"),
    }
    let s = crate::serve::selection_for(config, probe, Some("claude-code")).await;
    for (verb, list) in &s.lists {
        let _ = writeln!(out, "  {verb}: allowed {} ({verb}.backends)", names(list));
    }
    for (verb, b) in &s.configured {
        let _ = writeln!(out, "  {verb}: {} (configured)", b.program());
    }
    for line in &s.ignored {
        let _ = writeln!(out, "  ignored: {line}");
    }
    for (label, host) in [
        ("from Claude Code", "claude-code"),
        ("from Codex", "codex-mcp-client"),
    ] {
        let s = crate::serve::selection_for(config, probe, Some(host)).await;
        let _ = writeln!(out, "  review default {label}: {}", s.default.reason);
    }
    out
}

/// The config files for `cwd` and whether they load. Returns the report
/// and `false` when a file has an error.
pub fn render_config(user: Option<&std::path::Path>, cwd: &std::path::Path) -> (String, bool) {
    let mut out = String::from("config:\n");
    let repo = crate::config::repo_path(cwd);
    for (label, path) in [
        ("user", user.map(std::path::Path::to_path_buf)),
        ("repository", Some(repo)),
    ] {
        match path {
            Some(p) if p.is_file() => {
                let _ = writeln!(out, "  {label}: {}", p.display());
            }
            Some(p) => {
                let _ = writeln!(out, "  {label}: {} (none)", p.display());
            }
            None => {
                let _ = writeln!(out, "  {label}: no location (set SECONDO_CONFIG)");
            }
        }
    }
    let mut problems = Vec::new();
    for (path, repository) in [
        (user.map(std::path::Path::to_path_buf), false),
        (Some(crate::config::repo_path(cwd)), true),
    ] {
        if let Some(path) = path {
            for p in crate::config::problems(&path, repository) {
                problems.push(format!("{}: {p}", path.display()));
            }
        }
    }
    if !problems.is_empty() {
        for p in &problems {
            let _ = writeln!(out, "  problem: {p}");
        }
        return (out, false);
    }
    match crate::config::load(user, Some(cwd)) {
        Ok(c) => {
            let on = |b: bool| if b { "on" } else { "off" };
            let _ = writeln!(
                out,
                "  extra_args: {}, full access: {}",
                on(c.allow_extra_args()),
                on(c.allow_full_access())
            );
            (out, true)
        }
        Err(e) => {
            let _ = writeln!(out, "  problem: {}", e.message);
            (out, false)
        }
    }
}

/// Whether `secondo doctor` passes: some backend is installed, answered
/// `--version`, and is not reported signed out (a sign-in state that could
/// not be read is not held against it), no installed backend is below its minimum, the setup checks
/// pass, and no `SECONDO_*_BIN` named in `overridden` points at a missing
/// executable.
/// Every backend some tool's `backends` list allows, in no order; `None`
/// when a tool allows every backend.
pub fn allowed_by_any_tool(
    config: &crate::config::Config,
) -> Option<Vec<secondo_backends::BackendKind>> {
    use crate::config::Verb;
    let mut all = Vec::new();
    for verb in [Verb::Ask, Verb::Review, Verb::Challenge, Verb::Delegate] {
        for k in config.backends_for(verb)? {
            if !all.contains(&k) {
                all.push(k);
            }
        }
    }
    Some(all)
}

/// `allowed` is what the `backends` settings allow; `None` allows every
/// backend.
pub fn passes(
    probes: &[Probe],
    setup_ok: bool,
    overridden: &[secondo_backends::BackendKind],
    allowed: Option<&[secondo_backends::BackendKind]>,
) -> bool {
    let runnable = probes
        .iter()
        .filter(|p| allowed.is_none_or(|a| a.contains(&p.backend)))
        .any(|p| p.installed && p.version.is_some() && p.auth.state != AuthState::SignedOut);
    let too_old = probes.iter().any(Probe::blocks_sandboxed_delegate);
    let broken_override = probes
        .iter()
        .any(|p| overridden.contains(&p.backend) && !p.installed);
    runnable && setup_ok && !too_old && !broken_override
}

#[cfg(test)]
mod tests {
    use super::*;
    use secondo_backends::{Auth, BackendKind};

    fn probe(backend: BackendKind, installed: bool, state: AuthState) -> Probe {
        Probe {
            backend,
            installed,
            path: None,
            version: installed.then(|| "9.9.9".into()),
            version_status: VersionStatus::Untested,
            tested_version: "9.9.9".into(),
            auth: Auth {
                state,
                method: None,
                detail: None,
            },
            problems: vec![],
            next_step: None,
        }
    }

    #[test]
    fn doctor_passes_only_with_a_backend_that_can_run() {
        use AuthState::*;
        use BackendKind::*;
        let ok = |probes: &[Probe], over: &[BackendKind]| passes(probes, true, over, None);
        assert!(ok(
            &[probe(Claude, true, SignedIn), probe(Codex, false, Unknown)],
            &[]
        ));
        assert!(ok(
            &[
                probe(Claude, true, SignedOut),
                probe(Codex, true, Configured)
            ],
            &[]
        ));
        assert!(ok(&[probe(Claude, true, Unknown)], &[]));
        // Signed out everywhere, or nothing installed.
        assert!(!ok(
            &[probe(Claude, true, SignedOut), probe(Codex, false, Unknown)],
            &[]
        ));
        assert!(!ok(
            &[
                probe(Claude, true, SignedOut),
                probe(Codex, true, SignedOut)
            ],
            &[]
        ));
        assert!(!ok(
            &[probe(Claude, false, Unknown), probe(Codex, false, Unknown)],
            &[]
        ));
        // A SECONDO_*_BIN that points nowhere.
        assert!(!ok(
            &[probe(Claude, false, Unknown), probe(Codex, true, SignedIn)],
            &[Claude]
        ));
        assert!(!passes(&[probe(Codex, true, SignedIn)], false, &[], None));
        // The only ready backend is not allowed.
        assert!(!passes(
            &[probe(Codex, true, SignedIn)],
            true,
            &[],
            Some(&[Claude])
        ));
        assert!(passes(
            &[probe(Codex, true, SignedIn)],
            true,
            &[],
            Some(&[Codex])
        ));
        // A tool's own list counts toward what is allowed.
        let file: crate::config::File =
            toml::from_str("backends = [\"claude\"]\n[review]\nbackends = [\"codex\"]\n").unwrap();
        let allowed = allowed_by_any_tool(&crate::config::Config::from_file(file)).unwrap();
        assert!(passes(
            &[probe(Codex, true, SignedIn)],
            true,
            &[],
            Some(&allowed)
        ));
        // Found, but it never answered --version: it cannot run a job.
        let mut broken = probe(Codex, true, Configured);
        broken.version = None;
        assert!(!ok(&[broken, probe(Claude, false, Unknown)], &[]));
    }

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

    #[test]
    fn config_report_names_files_and_problems() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        std::fs::write(&user, "allow_extra_args = true\n").unwrap();
        let (out, ok) = render_config(Some(&user), dir.path());
        assert!(ok);
        assert!(out.contains("extra_args: on, full access: off"), "{out}");
        assert!(out.contains(".secondo.toml (none)"), "{out}");
        std::fs::write(dir.path().join(".secondo.toml"), "max_jobs = 9\n").unwrap();
        let (out, ok) = render_config(Some(&user), dir.path());
        assert!(!ok);
        assert!(
            out.contains("problem:") && out.contains("max_jobs"),
            "{out}"
        );
    }
}
