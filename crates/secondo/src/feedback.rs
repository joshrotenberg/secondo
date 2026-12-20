//! `secondo feedback`: a report to paste into an issue. It holds versions,
//! the doctor report and recent job metadata, with the home directory shown
//! as `~`. It never holds prompts, results, error messages or account
//! details.

use std::path::Path;

use secondo_backends::Probe;
use secondo_core::db::{Db, JobRecord};

/// Fields of each issue form in `.github/ISSUE_TEMPLATE`, as (template
/// file, field id, label). `/secondo:feedback` drafts issues with these
/// labels as headings, and a test keeps all three in step.
#[cfg(test)]
const FORM_FIELDS: &[(&str, &str, &str)] = &[
    ("bug.yml", "what-happened", "What happened"),
    ("bug.yml", "expected", "What you expected"),
    ("bug.yml", "steps", "Steps to reproduce"),
    ("bug.yml", "environment", "Environment"),
    ("feature.yml", "problem", "Problem"),
    ("feature.yml", "proposal", "Proposal"),
    ("feature.yml", "alternatives", "Alternatives"),
    ("feature.yml", "environment", "Environment"),
    ("feedback.yml", "feedback", "Feedback"),
    ("feedback.yml", "environment", "Environment"),
];

/// How many recent jobs the report lists.
const RECENT_JOBS: usize = 10;

/// Replace the home directory with `~` where it is a whole path prefix,
/// and cut the detail after ` - ` in a sign-in method (Codex prints a masked
/// API key there).
pub fn redact(text: &str, home: Option<&Path>) -> String {
    let mut out = text.to_string();
    if let Some(home) = home {
        let mut forms = vec![home.display().to_string()];
        if let Ok(real) = home.canonicalize() {
            forms.push(real.display().to_string());
        }
        // Windows paths may also appear with forward slashes.
        for i in 0..forms.len() {
            forms.push(forms[i].replace('\\', "/"));
        }
        forms.sort_by_key(|f| std::cmp::Reverse(f.len()));
        forms.dedup();
        for form in forms.iter().filter(|f| f.len() > 1) {
            out = replace_prefix(&out, form);
        }
    }
    out.lines()
        .map(|line| match (line.find("signed in ("), line.rfind(')')) {
            (Some(start), Some(end)) if end > start => {
                let inner = &line[start..end];
                match inner.find(" - ") {
                    Some(cut) => format!("{}{}", &line[..start + cut], &line[end..]),
                    None => line.to_string(),
                }
            }
            _ => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
        + if out.ends_with('\n') { "\n" } else { "" }
}

/// Replace `home` with `~` where the next character ends a path component.
/// On Windows the match ignores case.
fn replace_prefix(text: &str, home: &str) -> String {
    let fold = |s: &str| {
        if cfg!(windows) {
            s.to_ascii_lowercase()
        } else {
            s.to_string()
        }
    };
    let (hay, needle) = (fold(text), fold(home));
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut from = 0;
    while let Some(i) = hay[from..].find(&needle).map(|i| i + from) {
        let end = i + needle.len();
        let boundary = hay[end..].chars().next().is_none_or(|c| {
            matches!(c, '/' | '\\') || !(c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))
        });
        if boundary {
            out.push_str(&text[last..i]);
            out.push('~');
            last = end;
        }
        from = end;
    }
    out.push_str(&text[last..]);
    out
}

/// One line per job: no prompt, result or message, only metadata and the
/// error code.
fn job_line(r: &JobRecord) -> String {
    let i = &r.info;
    let code = r
        .envelope
        .as_ref()
        .and_then(|e| e.error.as_ref())
        .map(|e| {
            format!(
                " error={}",
                serde_json::to_value(e.code)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default()
            )
        })
        .unwrap_or_default();
    let duration = i
        .duration_ms
        .map(|d| format!(" {:.1}s", d as f64 / 1000.0))
        .unwrap_or_default();
    let state = serde_json::to_value(i.state)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    format!(
        "- {} {} {} {}{}{} sandbox={}",
        i.id, i.kind, i.backend, state, duration, code, i.resolved.sandbox
    )
}

/// The report, as Markdown.
pub fn render(
    probes: &[Probe],
    doctor: &str,
    jobs: Option<&[JobRecord]>,
    home: Option<&Path>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("- secondo {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!(
        "- OS: {} {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    for p in probes {
        // As doctor says it: a binary without a readable version is
        // installed with an unknown version, not missing.
        let version = match (&p.version, p.installed) {
            (Some(v), _) => v.as_str(),
            (None, true) => "version unknown",
            (None, false) => "not found",
        };
        out.push_str(&format!(
            "- {}: {} ({})\n",
            p.backend.program(),
            version,
            if p.installed {
                "installed"
            } else {
                "not installed"
            }
        ));
    }
    out.push_str("\n<details><summary>secondo doctor</summary>\n\n```text\n");
    out.push_str(doctor.trim_end());
    out.push_str("\n```\n\n</details>\n\n### Recent jobs\n\n");
    match jobs {
        Some([]) | None => out.push_str("None recorded.\n"),
        Some(jobs) => {
            for r in jobs.iter().take(RECENT_JOBS) {
                out.push_str(&job_line(r));
                out.push('\n');
            }
        }
    }
    redact(&out, home)
}

/// Recent jobs from the state database, if it exists. Never creates it.
pub fn recent_jobs(state_dir: Option<&Path>) -> Option<Vec<JobRecord>> {
    let db_path = state_dir?.join("state.db");
    if !db_path.is_file() {
        return None;
    }
    Db::open(&db_path).ok()?.list(false, RECENT_JOBS).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_home_directory_is_shown_as_a_tilde() {
        let home = Path::new("/Users/someone");
        let text = "workspace /Users/someone/code/app and /Users/someone";
        assert_eq!(redact(text, Some(home)), "workspace ~/code/app and ~");
        // Not a path prefix: another user whose name starts the same way.
        assert_eq!(redact("/Users/someone2/x", Some(home)), "/Users/someone2/x");
        let win = Path::new(r"C:\Users\someone");
        assert_eq!(
            redact(r"C:\Users\someone\x and C:/Users/someone/y", Some(win)),
            r"~\x and ~/y"
        );
    }

    #[test]
    fn a_masked_api_key_after_the_sign_in_method_is_cut() {
        let text = "codex: 0.179.0, signed in (an API key - sk-abc***xyz)\nnext\n";
        assert_eq!(
            redact(text, None),
            "codex: 0.179.0, signed in (an API key)\nnext\n"
        );
    }

    #[test]
    fn an_unreadable_version_is_not_reported_as_missing() {
        use secondo_backends::{Auth, AuthState, BackendKind, VersionStatus};
        let probe = |installed| Probe {
            backend: BackendKind::Codex,
            installed,
            path: installed.then(|| "/usr/local/bin/codex".into()),
            version: None,
            version_status: VersionStatus::Unknown,
            tested_version: "0.177.4".into(),
            auth: Auth {
                state: AuthState::Unknown,
                method: None,
                detail: None,
            },
            problems: vec![],
            next_step: None,
        };
        let report = render(&[probe(true), probe(false)], "", None, None);
        assert!(
            report.contains("- codex: version unknown (installed)"),
            "{report}"
        );
        assert!(
            report.contains("- codex: not found (not installed)"),
            "{report}"
        );
    }

    #[test]
    fn the_report_names_versions_and_holds_no_home_path() {
        let home = Path::new("/home/tester");
        let report = render(
            &[],
            "state directory: /home/tester/.local/state/secondo",
            None,
            Some(home),
        );
        assert!(report.contains(env!("CARGO_PKG_VERSION")));
        assert!(report.contains("~/.local/state/secondo"));
        assert!(!report.contains("/home/tester"));
        assert!(report.contains("None recorded."));
    }

    #[test]
    fn issue_forms_and_the_feedback_command_share_their_fields() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let forms = root.join(".github/ISSUE_TEMPLATE");
        for (file, id, label) in FORM_FIELDS {
            let text =
                std::fs::read_to_string(forms.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
            assert!(
                text.contains(&format!("id: {id}")),
                "{file} lacks field {id}"
            );
            assert!(
                text.contains(&format!("label: {label}")),
                "{file} lacks label {label}"
            );
        }
        for command in [
            "crates/secondo/plugins/claude/commands/feedback.md",
            "crates/secondo/plugins/codex/skills/secondo-feedback/SKILL.md",
        ] {
            let text = std::fs::read_to_string(root.join(command)).unwrap();
            for (_, _, label) in FORM_FIELDS {
                assert!(
                    text.contains(&format!("### {label}")),
                    "{command} lacks ### {label}"
                );
            }
            assert!(text.contains("secondo feedback"), "{command}");
            // The gh path labels issues as the forms and CONTRIBUTING.md do.
            for label in ["--label area/<area>", "--label bug"] {
                assert!(text.contains(label), "{command} lacks {label}");
            }
        }
        // Every form in the directory is covered.
        for entry in std::fs::read_dir(&forms).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if name != "config.yml" {
                assert!(
                    FORM_FIELDS.iter().any(|(f, _, _)| *f == name),
                    "{name} not in FORM_FIELDS"
                );
            }
        }
    }
}
