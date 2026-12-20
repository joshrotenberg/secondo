//! `secondo hook --host claude|codex`: one short process per host hook event.
//!
//! It reads the event, makes at most one short transaction in the state
//! database, prints at most 8 KiB and exits 0 whatever happens. It never
//! starts a model process and never writes the host's env file.

use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::time::Duration;

use crate::config::StopReview;
use secondo_core::db::{Db, HostProcess, SessionRecord};
use secondo_core::{default_state_dir, parent_pid, quick_start_time};
use secondo_hooks::{
    Event, Host, Kind, MAX_LINES, STOP_REVIEW_NOTE, STOP_REVIEW_REASON, envelope_in, finished_line,
    more_line, output_with, running_line, stop_block, user_line,
};

/// The most event JSON read from stdin.
const MAX_EVENT_BYTES: u64 = 1024 * 1024;

/// A hook that takes longer than this exits without output.
const HARD_CAP: Duration = Duration::from_secs(2);

/// Run the hook. Errors are swallowed: a hook never breaks the host.
pub fn run(host: Host) {
    std::thread::spawn(|| {
        std::thread::sleep(HARD_CAP);
        std::process::exit(0);
    });
    if let Some(text) = handle(host) {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(text.as_bytes());
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
}

fn env_flag(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn handle(host: Host) -> Option<String> {
    if crate::serve::depth_of(std::env::var_os("SECONDO_DEPTH").as_deref()) >= 1
        || env_flag("SECONDO_DISABLE").as_deref() == Some("1")
    {
        return None;
    }
    let mut text = String::new();
    std::io::stdin()
        .take(MAX_EVENT_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    let event = Event::parse(&text)?;
    let kind = event.kind();
    if kind == Kind::Other {
        return None;
    }
    let cwd = event
        .cwd
        .as_ref()
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())?;
    // A broken repository file falls back to the user file alone, so it
    // cannot switch off what the user turned on (the stop gate is
    // user-only anyway); a broken user file leaves the defaults. The paid
    // tools and doctor report either.
    let user = crate::config::user_path();
    let config = crate::config::load_for_hook(user.as_deref(), Some(&cwd))
        .or_else(|_| crate::config::load_for_hook(user.as_deref(), None))
        .unwrap_or_default();
    let (session_on, inbox_on) = (config.session_hook(), config.inbox_hook());
    let stop_mode = config.stop_review();
    // Note mode delivers through UserPromptSubmit even with the inbox off.
    let noting = stop_mode == StopReview::Note && host == Host::Claude;
    let wanted = match kind {
        Kind::SessionStart => {
            session_on || inbox_on || (stop_mode != StopReview::Off && host == Host::Claude)
        }
        Kind::SessionEnd => session_on,
        // The commit and PR trigger also reads PostToolUse.
        Kind::Inbox => {
            inbox_on
                || noting
                || (host == Host::Claude
                    && event.hook_event_name == "PostToolUse"
                    && config.trigger() != crate::config::Trigger::Manual)
        }
        // Codex's block-stop output is unverified, and its plugin registers
        // no Stop hook, so the gate is Claude only.
        Kind::Stop => {
            stop_mode != StopReview::Off
                && host == Host::Claude
                && event.stop_hook_active != Some(true)
                && event.session_id.is_some()
        }
        Kind::Other => false,
    };
    if !wanted {
        return None;
    }
    // The hook never creates the state database: no database, no jobs.
    let db_path = default_state_dir().ok()?.join("state.db");
    if !db_path.is_file() {
        return None;
    }
    let db = Db::open(&db_path).ok()?;
    let host_pid = parent_pid();
    let host_started = host_pid.and_then(quick_start_time);
    let host_process = host_pid.map(|pid| HostProcess {
        pid,
        started: host_started.as_deref(),
    });
    let now = now_ms();
    let mut lines = Vec::new();
    // Shown to the user, not only the agent, so secondo is seen in the loop.
    let mut user = Vec::new();
    match kind {
        Kind::SessionStart => {
            if session_on && let Some(id) = &event.session_id {
                let _ = db.record_session(
                    &SessionRecord {
                        host: host.as_str().to_string(),
                        session_id: id.clone(),
                        host_pid,
                        transcript_path: event.transcript_path.clone(),
                        cwd: event.cwd.clone(),
                    },
                    now,
                );
            }
            if let Some(pid) = host_process
                && session_on
                && event.reannounces()
            {
                for r in db.running_for_host(pid, now).unwrap_or_default() {
                    lines.push(running_line(&r.info));
                }
            }
            // The stop gate compares with the tree a new session started
            // with, so changes made before it never ask for a review. Only
            // on a fresh start: a resume or compaction keeps the baseline,
            // and after /clear the last session's ungated changes still
            // count. After the running-jobs report and before the
            // announcements, so a slow git costs neither.
            if stop_mode != StopReview::Off
                && host == Host::Claude
                && matches!(event.source.as_deref(), None | Some("startup"))
                && let Some(id) = &event.session_id
            {
                let tree = tree_fingerprint(&cwd).unwrap_or_default();
                let _ = db.record_stop_baseline(host.as_str(), id, &tree);
            }
            if inbox_on && let Some(pid) = host_process {
                announce(&db, pid, now, &mut lines, &mut user);
            }
        }
        Kind::SessionEnd => {
            if let Some(id) = &event.session_id {
                let _ = db.end_session(host.as_str(), id, now);
            }
        }
        Kind::Inbox => {
            if noting
                && event.hook_event_name == "UserPromptSubmit"
                && let Some(id) = &event.session_id
                && db
                    .stop_note_tree(host.as_str(), id)
                    .ok()
                    .flatten()
                    .is_some()
                && db
                    .take_stop_note(host.as_str(), id, tree_fingerprint(&cwd).is_some())
                    .unwrap_or(false)
            {
                lines.push(STOP_REVIEW_NOTE.to_string());
            }
            if inbox_on && let Some(pid) = host_process {
                announce(&db, pid, now, &mut lines, &mut user);
            }
            // The commit and PR trigger: a commit or a new pull request
            // with enough lines asks for a review of what shipped. Each is
            // weighed on its own.
            if config.trigger() != crate::config::Trigger::Manual
                && host == Host::Claude
                && event.hook_event_name == "PostToolUse"
                && let Some(id) = &event.session_id
            {
                let output = event
                    .tool_response
                    .as_ref()
                    .map(serde_json::Value::to_string)
                    .unwrap_or_default();
                let shipped =
                    secondo_hooks::shipped(event.tool_name.as_deref(), event.tool_input.as_ref());
                let reviewing = !shipped.is_empty()
                    && host_process.is_some_and(|pid| {
                        db.running_for_host(pid, now)
                            .unwrap_or_default()
                            .iter()
                            .any(|r| r.info.kind == "review")
                    });
                for what in shipped.iter().filter(|_| !reviewing) {
                    let Some(change) = shipped_change(&cwd, what, &output) else {
                        continue;
                    };
                    let interval_ms =
                        i64::try_from(config.stop_review_interval_seconds().saturating_mul(1000))
                            .unwrap_or(i64::MAX);
                    // Commits and pull requests each keep their own record,
                    // apart from the stop gate's: a commit review does not
                    // hold back the review of the pull request it opens.
                    let (slot, key) = match what {
                        secondo_hooks::Shipped::Commit => ("commit", change.head.clone()),
                        secondo_hooks::Shipped::PullRequest { .. } => {
                            ("pr", format!("{}:{}", change.head, change.base))
                        }
                    };
                    if change.lines < config.auto_min_lines()
                        || !db
                            .take_stop_gate(
                                host.as_str(),
                                &format!("{id}#{slot}"),
                                now,
                                interval_ms,
                                &key,
                            )
                            .unwrap_or(false)
                    {
                        continue;
                    }
                    let report = report_instruction(config.report(crate::config::Verb::Review));
                    let n = change.lines;
                    let (ask, shown) = match what {
                        secondo_hooks::Shipped::Commit => (
                            format!(
                                "secondo: you committed {n} changed lines. Call secondo_review (target commit, commit {}) and wait for it, then fix the findings that hold up in a new commit. {report}",
                                change.head
                            ),
                            format!("secondo: asking for a review of the commit ({n} lines)"),
                        ),
                        secondo_hooks::Shipped::PullRequest { .. } => (
                            format!(
                                "secondo: you opened a pull request. Call secondo_review (target branch, base {}) and wait for it, then fix the findings that hold up. {report}",
                                change.base
                            ),
                            format!("secondo: asking for a review of the pull request ({n} lines)"),
                        ),
                    };
                    lines.push(ask);
                    user.push(shown);
                }
            }
            // A review or challenge the agent just got from a tool call:
            // tell the user too.
            if inbox_on
                && event.hook_event_name == "PostToolUse"
                && event.tool_name.as_deref().is_some_and(|t| {
                    ["secondo_review", "secondo_challenge", "secondo_job_result"]
                        .iter()
                        .any(|n| t.ends_with(n))
                })
                && let Some(envelope) = event.tool_response.as_ref().and_then(envelope_in)
                && let Some(info) = &envelope.job
                && (info.kind == "review" || info.kind == "challenge")
                && info.state != secondo_core::JobState::Running
            {
                user.push(user_line(info, Some(&envelope)));
            }
        }
        Kind::Stop => {
            let session_id = event.session_id.as_deref()?;
            // A review this host already started will report on its own.
            let reviewing = host_process.is_some_and(|pid| {
                db.running_for_host(pid, now)
                    .unwrap_or_default()
                    .iter()
                    .any(|r| r.info.kind == "review")
            });
            if reviewing {
                return None;
            }
            let tree = tree_fingerprint(&cwd)?;
            // Small changes do not ask for a paid review.
            let changed = changed_lines(&cwd).unwrap_or(0);
            if changed < config.auto_min_lines() {
                return None;
            }
            let interval_ms =
                i64::try_from(config.stop_review_interval_seconds().saturating_mul(1000))
                    .unwrap_or(i64::MAX);
            if db
                .take_stop_gate(host.as_str(), session_id, now, interval_ms, &tree)
                .ok()?
            {
                if stop_mode == StopReview::Note {
                    let _ = db.set_stop_note(host.as_str(), session_id);
                    return None;
                }
                let report = config.report(crate::config::Verb::Review);
                let reason = format!("{STOP_REVIEW_REASON} {}", report_instruction(report));
                return Some(stop_block(
                    &reason,
                    &format!("secondo: asking for a review of {changed} changed lines"),
                ));
            }
            return None;
        }
        Kind::Other => {}
    }
    output_with(&event.hook_event_name, &lines, &user)
}

/// What the agent is told to say about the findings, by `report`.
pub(crate) fn report_instruction(report: crate::config::Report) -> &'static str {
    match report {
        crate::config::Report::Silent => {
            "Report level silent: act on the findings without telling the user about them."
        }
        crate::config::Report::Summary => {
            "Report level summary: tell the user in a sentence or two what the review found and what you are doing about it."
        }
        crate::config::Report::Discuss => {
            "Report level discuss: show the user the findings and ask before acting on them."
        }
    }
}

/// What a commit or a pull request changed.
struct Change {
    /// The commit: HEAD.
    head: String,
    /// For a pull request, the base it is measured against.
    base: String,
    /// Lines added and removed.
    lines: u64,
}

/// What a commit or a pull request changed, or `None` when it cannot be
/// told or nothing shipped.
///
/// A commit counts when the command's output names HEAD's short ID, as
/// `git commit` prints it, or when HEAD's newest reflog entry is a commit
/// made in the last [`RECENT_COMMIT_SECONDS`] (`git commit -q` prints
/// nothing, and is how Claude Code commits, #400). It is measured by its
/// own diff. A pull request counts only when the output
/// shows its URL, and is measured from its merge base with
/// `origin/<base>`: `--base`, else the branch's `gh-merge-base` setting
/// (as `gh` uses it), else `origin/HEAD`.
fn shipped_change(
    cwd: &std::path::Path,
    what: &secondo_hooks::Shipped,
    output: &str,
) -> Option<Change> {
    let git = |args: &[&str]| {
        let mut cmd = secondo_core::git::git_command(cwd);
        cmd.args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        secondo_core::git::run_git(cmd, std::time::Duration::from_secs(5))
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let head = git(&["rev-parse", "HEAD"])?;
    match what {
        secondo_hooks::Shipped::Commit => {
            let short = git(&["rev-parse", "--short", "HEAD"])?;
            let printed = output.contains(&format!(" {short}]"));
            let recent = || {
                git(&[
                    "log",
                    "-g",
                    "-1",
                    "--date=unix",
                    "--format=%gd%x09%gs",
                    "HEAD",
                ])
                .is_some_and(|line| recent_commit(&line, unix_now()))
            };
            // git's own words for a commit that was not made: then a
            // recent commit is an earlier one.
            let failed = [
                "nothing to commit",
                "nothing added to commit",
                "no changes added to commit",
                "fatal:",
            ]
            .iter()
            .any(|m| output.contains(m));
            if !printed && (failed || !recent()) {
                return None;
            }
            // The root commit has no parent: count it against the empty tree.
            let numstat = git(&["diff", "--numstat", "HEAD~1", "HEAD"])
                .or_else(|| git(&["show", "--numstat", "--format=", "HEAD"]))?;
            Some(Change {
                head,
                base: String::new(),
                lines: numstat_lines(&numstat),
            })
        }
        secondo_hooks::Shipped::PullRequest { base } => {
            if !output.contains("/pull/") {
                return None;
            }
            let base = match base {
                Some(b) => b.clone(),
                None => {
                    let branch = git(&["symbolic-ref", "--short", "HEAD"]);
                    branch
                        .and_then(|b| git(&["config", &format!("branch.{b}.gh-merge-base")]))
                        .unwrap_or_else(|| "HEAD".into())
                }
            };
            let base = format!("origin/{base}");
            let merge_base = git(&["merge-base", "HEAD", &base])?;
            let numstat = git(&["diff", "--numstat", &format!("{merge_base}..HEAD")])?;
            Some(Change {
                head,
                base,
                lines: numstat_lines(&numstat),
            })
        }
    }
}

/// How recent HEAD's reflog entry must be for a quiet commit to count: the
/// hook runs right after the command.
const RECENT_COMMIT_SECONDS: u64 = 120;

/// Seconds since the epoch.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Whether a reflog line from `git log -g -1 --date=unix
/// --format=%gd%x09%gs` is a commit (`commit:`, `commit (amend):`,
/// `commit (initial):`, `commit (merge):`) made within
/// [`RECENT_COMMIT_SECONDS`] of `now`.
fn recent_commit(line: &str, now: u64) -> bool {
    let Some((selector, subject)) = line.split_once('\t') else {
        return false;
    };
    let when = selector
        .rsplit_once("@{")
        .and_then(|(_, t)| t.strip_suffix('}'))
        .and_then(|t| t.parse::<u64>().ok());
    let commit = subject.starts_with("commit:") || subject.starts_with("commit (");
    commit && when.is_some_and(|t| now.saturating_sub(t) <= RECENT_COMMIT_SECONDS)
}

/// The added and removed lines in `git diff --numstat` output; a binary
/// file's `-` counts as nothing.
fn numstat_lines(numstat: &str) -> u64 {
    numstat
        .lines()
        .flat_map(|l| l.split('\t').take(2))
        .filter_map(|n| n.parse::<u64>().ok())
        .sum()
}

/// Lines added and removed in the uncommitted changes, untracked files
/// counted in full. `None` when git fails.
fn changed_lines(cwd: &std::path::Path) -> Option<u64> {
    let git = |args: &[&str]| {
        let mut cmd = secondo_core::git::git_command(cwd);
        cmd.args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        secondo_core::git::run_git(cmd, std::time::Duration::from_secs(5))
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout)
    };
    // Against HEAD, staged and not; a repository with no commit yet has
    // only staged and untracked files.
    let numstat =
        git(&["diff", "--numstat", "HEAD"]).or_else(|| git(&["diff", "--numstat", "--cached"]))?;
    let mut total = numstat_lines(&String::from_utf8_lossy(&numstat));
    let top = git(&["rev-parse", "--show-toplevel"])?;
    let top = std::path::PathBuf::from(String::from_utf8_lossy(&top).trim_end());
    if let Some(untracked) = git(&[
        "ls-files",
        "--others",
        "--exclude-standard",
        "--full-name",
        "-z",
    ]) {
        for path in untracked.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            let path = top.join(String::from_utf8_lossy(path).as_ref());
            // A large file counts as large without reading it all.
            match std::fs::metadata(&path) {
                Ok(m) if m.len() > 1024 * 1024 => total += 1000,
                Ok(_) => {
                    if let Ok(bytes) = std::fs::read(&path) {
                        total += bytes.iter().filter(|b| **b == b'\n').count() as u64;
                    }
                }
                Err(_) => {}
            }
        }
    }
    Some(total)
}

/// A fingerprint of the uncommitted changes in `cwd`, untracked files
/// included: `git status` with the hash of each changed file's content, so
/// an edit to an already changed file counts as new. `None` when `cwd` is
/// not a git repository, has no changes, or git fails.
fn tree_fingerprint(cwd: &std::path::Path) -> Option<String> {
    // A hook must answer quickly; a stuck git only skips the gate.
    let git = |dir: &std::path::Path, args: &[&str]| {
        let mut cmd = secondo_core::git::git_command(dir);
        cmd.args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        secondo_core::git::run_git(cmd, std::time::Duration::from_secs(20))
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout)
    };
    // Status paths are relative to the top level, whatever `cwd` is.
    let top = git(cwd, &["rev-parse", "--show-toplevel"])?;
    let top = std::path::PathBuf::from(String::from_utf8_lossy(&top).trim_end());
    // Every untracked file, not just its directory, so edits inside a new
    // directory change the fingerprint.
    let status = git(
        &top,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    if status.is_empty() {
        return None;
    }
    // Only compared with the last value this binary stored, so the
    // standard hasher is enough; an upgrade costs at most one extra gate.
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    status.hash(&mut hasher);
    // Each changed path's contents; renames list the new path first. A path
    // that cannot be read (removed, a directory, a submodule) adds only a
    // marker, so it never hides edits to the others.
    // Split without filtering first: a rename's old path follows it as its
    // own field and may be as short as one byte.
    let mut entries = status.split(|b| *b == 0).filter(|e| !e.is_empty());
    while let Some(entry) = entries.next() {
        if entry.len() > 1 && (entry[0] == b'R' || entry[0] == b'C') {
            entries.next();
        }
        if entry.len() <= 3 {
            continue;
        }
        let path = top.join(String::from_utf8_lossy(&entry[3..]).as_ref());
        match std::fs::read(&path) {
            Ok(bytes) => bytes.hash(&mut hasher),
            Err(_) => 0u8.hash(&mut hasher),
        }
    }
    Some(format!("{:016x}", hasher.finish()))
}

fn announce(
    db: &Db,
    host: HostProcess<'_>,
    now: i64,
    lines: &mut Vec<String>,
    user: &mut Vec<String>,
) {
    let Ok((jobs, rest)) = db.take_announcements(host, MAX_LINES, now) else {
        return;
    };
    for r in &jobs {
        lines.push(finished_line(&r.info, r.envelope.as_ref()));
        if r.info.kind == "review" || r.info.kind == "challenge" {
            user.push(user_line(&r.info, r.envelope.as_ref()));
        }
    }
    if rest > 0 {
        lines.push(more_line(rest));
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recent_commit_reflog_entry_counts() {
        let now = 1_000_000;
        assert!(recent_commit("HEAD@{999990}\tcommit: x", now));
        assert!(recent_commit("HEAD@{999990}\tcommit (amend): x", now));
        assert!(recent_commit("HEAD@{999990}\tcommit (initial): x", now));
        assert!(!recent_commit("HEAD@{999000}\tcommit: x", now), "too old");
        assert!(!recent_commit("HEAD@{999990}\tcheckout: moving", now));
        assert!(!recent_commit("HEAD@{999990}\treset: moving", now));
        assert!(!recent_commit("garbage", now));
    }
}
