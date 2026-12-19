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

/// Replace the home directory with `~` wherever it appears.
pub fn redact(text: &str, home: Option<&Path>) -> String {
    let Some(home) = home.map(|h| h.display().to_string()) else {
        return text.to_string();
    };
    if home.len() < 2 {
        return text.to_string();
    }
    let mut out = text.replace(&home, "~");
    // Windows paths may also appear with forward slashes.
    let forward = home.replace('\\', "/");
    if forward != home {
        out = out.replace(&forward, "~");
    }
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
    let mut out = String::from("### Environment\n\n");
    out.push_str(&format!("- secondo {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!(
        "- OS: {} {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    for p in probes {
        let version = p.version.as_deref().unwrap_or("not found");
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
        let win = Path::new(r"C:\Users\someone");
        assert_eq!(
            redact(r"C:\Users\someone\x and C:/Users/someone/y", Some(win)),
            r"~\x and ~/y"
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
            "plugins/claude/commands/feedback.md",
            "plugins/codex/skills/secondo-feedback/SKILL.md",
        ] {
            let text = std::fs::read_to_string(root.join(command)).unwrap();
            for (_, _, label) in FORM_FIELDS {
                assert!(
                    text.contains(&format!("### {label}")),
                    "{command} lacks ### {label}"
                );
            }
            assert!(text.contains("secondo feedback"), "{command}");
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
