//! `secondo statusline`: one short line for Claude Code's `statusLine`,
//! about the last review or challenge in the session's repository.
//!
//! It reads the status line JSON from stdin, opens the state database read
//! only when it exists, prints at most one line and exits 0 whatever
//! happens. It never starts a model process.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use secondo_core::db::{Db, JobRecord};
use secondo_core::{JobState, default_state_dir};

/// Print the line, or nothing.
pub fn run() {
    if let Some(line) = line() {
        println!("{line}");
    }
}

fn line() -> Option<String> {
    let mut text = String::new();
    std::io::stdin()
        .take(256 * 1024)
        .read_to_string(&mut text)
        .ok()?;
    let input: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    let cwd = input
        .pointer("/workspace/current_dir")
        .or_else(|| input.get("cwd"))
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())?;
    let db_path = default_state_dir().ok()?.join("state.db");
    if !db_path.is_file() {
        return None;
    }
    let db = Db::open(&db_path).ok()?;
    let jobs = db.list(false, 50).ok()?;
    let job = latest_for(&jobs, &cwd)?;
    Some(describe(job, now_s()))
}

/// The newest review or challenge whose workspace holds `cwd`, as given or
/// with its symlinks resolved (#426). Only `cwd` is resolved: a link a job
/// recorded may point elsewhere by now.
fn latest_for<'a>(jobs: &'a [JobRecord], cwd: &Path) -> Option<&'a JobRecord> {
    let real = std::fs::canonicalize(cwd).ok();
    let holds = |workspace: &str| {
        cwd.starts_with(workspace) || real.as_ref().is_some_and(|r| r.starts_with(workspace))
    };
    jobs.iter()
        .filter(|r| r.info.kind == "review" || r.info.kind == "challenge")
        .filter(|r| holds(&r.info.workspace))
        .max_by(|a, b| a.info.created_at.cmp(&b.info.created_at))
}

fn describe(job: &JobRecord, now: i64) -> String {
    let info = &job.info;
    let mode = info
        .resolved
        .mode
        .as_deref()
        .map(|m| format!(" ({m})"))
        .unwrap_or_default();
    let head = format!("secondo: {} on {}{mode}", info.kind, info.backend);
    if info.state == JobState::Running {
        return format!("{head} running");
    }
    let findings = job
        .envelope
        .as_ref()
        .and_then(|e| e.result.as_ref())
        .and_then(|r| r.get("findings"))
        .and_then(serde_json::Value::as_array)
        .map(Vec::len);
    let outcome = match (info.state, findings) {
        (JobState::Completed, Some(n)) => format!("{n} finding{}", if n == 1 { "" } else { "s" }),
        (JobState::Completed, None) => "done".to_string(),
        (JobState::Failed, _) => "failed".to_string(),
        (JobState::TimedOut, _) => "timed out".to_string(),
        (JobState::Cancelled, _) => "cancelled".to_string(),
        (JobState::Running, _) => unreachable!(),
    };
    let ended = time::OffsetDateTime::parse(
        &info.created_at,
        &time::format_description::well_known::Rfc3339,
    )
    .ok()
    .map(|t| t.unix_timestamp() + info.duration_ms.map_or(0, |d| (d / 1000) as i64));
    match ended {
        Some(at) => format!("{head}: {outcome}, {} ago", ago(now - at)),
        None => format!("{head}: {outcome}"),
    }
}

/// `40s`, `5m`, `3h` or `2d`.
fn ago(seconds: i64) -> String {
    let s = seconds.max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

fn now_s() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use secondo_core::{Envelope, JobInfo, Resolved};
    use serde_json::json;

    fn job(kind: &str, state: JobState, workspace: &str, created: &str) -> JobRecord {
        JobRecord {
            info: JobInfo {
                id: "j-1".into(),
                kind: kind.into(),
                state,
                backend: "codex".into(),
                workspace: workspace.into(),
                resolved: Resolved {
                    mode: Some("cross".into()),
                    ..Resolved::default()
                },
                session: None,
                host_session: None,
                created_at: created.into(),
                duration_ms: Some(60_000),
            },
            server_id: "s".into(),
            pid: None,
            envelope: Some(Envelope {
                ok: true,
                job: None,
                result: Some(json!({"findings": [{}, {}]})),
                raw: None,
                usage: None,
                warnings: Vec::new(),
                error: None,
                next_step: None,
            }),
        }
    }

    #[test]
    fn the_line_names_the_last_review_in_the_repository() {
        let jobs = vec![
            job("review", JobState::Completed, "/w", "2026-12-20T00:00:00Z"),
            job("ask", JobState::Completed, "/w", "2026-12-20T01:00:00Z"),
            job(
                "review",
                JobState::Completed,
                "/other",
                "2026-12-20T02:00:00Z",
            ),
        ];
        let last = latest_for(&jobs, Path::new("/w/src")).unwrap();
        // Ended at 00:01:00; five minutes later.
        let now = 1797724800 + 60 + 300;
        assert_eq!(
            describe(last, now),
            "secondo: review on codex (cross): 2 findings, 5m ago"
        );
        assert!(latest_for(&jobs, Path::new("/elsewhere")).is_none());
        let running = job("challenge", JobState::Running, "/w", "2026-12-20T03:00:00Z");
        assert_eq!(
            describe(&running, now),
            "secondo: challenge on codex (cross) running"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_finds_its_review() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (real, link) = (root.join("real"), root.join("link"));
        std::fs::create_dir_all(real.join("src")).unwrap();
        std::fs::create_dir(root.join("other")).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let at = |workspace: &Path| {
            [job(
                "review",
                JobState::Completed,
                workspace.to_str().unwrap(),
                "2026-12-20T00:00:00Z",
            )]
        };
        assert!(latest_for(&at(&real), &link.join("src")).is_some());
        // Recorded through the link, asked through the link.
        assert!(latest_for(&at(&link), &link.join("src")).is_some());
        // The link now points elsewhere: its old review is not `real`'s.
        assert!(latest_for(&at(&link), &real.join("src")).is_none());
        assert!(latest_for(&at(&real), &root.join("other")).is_none());
        // A directory that is gone is compared as given.
        assert!(latest_for(&at(&real), &real.join("gone")).is_some());
    }
}
