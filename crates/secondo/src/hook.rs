//! `secondo hook --host claude|codex`: one short process per host hook event.
//!
//! It reads the event, makes at most one short transaction in the state
//! database, prints at most 8 KiB and exits 0 whatever happens. It never
//! starts a model process and never writes the host's env file.

use std::collections::{HashMap, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::StopReview;
use secondo_core::db::{Db, HostProcess, SessionRecord};
use secondo_core::{default_state_dir, parent_pid, quick_start_time};
use secondo_hooks::{
    Event, Host, Kind, MAX_LINES, STOP_REVIEW_NOTE, STOP_REVIEW_REASON, envelope_in, finished_line,
    more_line, output_with, running_line, stop_block, user_line,
};

/// The most event JSON read from stdin.
const MAX_EVENT_BYTES: u64 = 1024 * 1024;

const FINGERPRINT_BUFFER_BYTES: usize = 64 * 1024;

/// A hook that takes longer than this exits without output.
const HARD_CAP: Duration = Duration::from_secs(2);

/// How long after the hook starts a session start may still be reading
/// the changes for its stop baseline. Past it the baseline is saved without
/// them, well inside [`HARD_CAP`].
const BASELINE_CHANGES_BUDGET: Duration = Duration::from_millis(800);

/// Run the hook. Errors are swallowed: a hook never breaks the host.
pub fn run(host: Host) {
    let started = Instant::now();
    std::thread::spawn(|| {
        std::thread::sleep(HARD_CAP);
        std::process::exit(0);
    });
    if let Some(text) = handle(host, started) {
        emit(&text);
    }
}

/// Write the hook's output and flush it, so nothing run afterwards can
/// lose it.
fn emit(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

fn env_flag(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn handle(host: Host, started: Instant) -> Option<String> {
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
    let mut lines = Vec::new();
    let mut user = Vec::new();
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
                    && after_tool(&event)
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
        // Only a `Bash` call that commits, for the commit trigger.
        Kind::BeforeTool => {
            host == Host::Claude
                && config.trigger() != crate::config::Trigger::Manual
                && event.session_id.is_some()
                && secondo_hooks::shipped(event.tool_name.as_deref(), event.tool_input.as_ref())
                    .contains(&secondo_hooks::Shipped::Commit)
        }
        Kind::Other => false,
    };
    if !wanted {
        return finish(host, &event, lines, user);
    }
    // The hook never creates the state database: no database, no jobs.
    let Some(db_path) = default_state_dir().ok().map(|d| d.join("state.db")) else {
        return finish(host, &event, lines, user);
    };
    if !db_path.is_file() {
        return finish(host, &event, lines, user);
    }
    let Ok(db) = Db::open(&db_path) else {
        return finish(host, &event, lines, user);
    };
    let host_pid = parent_pid();
    let host_started = host_pid.and_then(quick_start_time);
    let host_process = host_pid.map(|pid| HostProcess {
        pid,
        started: host_started.as_deref(),
    });
    let now = now_ms();
    // `user` is shown to the user, not only the agent, so secondo is seen
    // in the loop.
    match kind {
        Kind::BeforeTool => {
            // HEAD before the call, so the call after it can tell whether
            // it made a commit, even a quiet one (#400). An unborn branch
            // records an empty HEAD, so a first commit counts too.
            if let Some(path) = head_record(&event) {
                let dir = path.parent()?;
                let _ = std::fs::create_dir_all(dir);
                sweep_head_records(dir);
                let _ = std::fs::write(&path, current_head(&cwd).unwrap_or_default());
            }
            return None;
        }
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
            // count.
            let baseline = (stop_mode != StopReview::Off
                && host == Host::Claude
                && matches!(event.source.as_deref(), None | Some("startup")))
            .then_some(event.session_id.as_deref())
            .flatten();
            if inbox_on && let Some(pid) = host_process {
                announce(&db, pid, now, &mut lines, &mut user);
            }
            // The baseline is taken last, after the output is written: its
            // git commands and file reads can outlast the hook's time
            // limit, and must not cost the announcements or the plugin
            // notice with it.
            //
            // The baseline is saved first, without waiting for the
            // changes to be read: that only tells binaries apart, and
            // stopping a git that outlasts its limit can itself take
            // longer than the hook has left. So changes made before the
            // session never ask for a review, whatever that command
            // does. The part for binaries is added after, only if the
            // changes were read well inside the hook's limit.
            if let Some(id) = baseline {
                if let Some(text) = finish(host, &event, lines, user) {
                    emit(&text);
                }
                let status = working_tree_status(&cwd);
                let plain = status
                    .as_ref()
                    .and_then(|(top, status)| fingerprint_status(top, status, None));
                let tree = plain.as_ref().map(Fingerprint::stored).unwrap_or_default();
                let _ = db.record_stop_baseline(host.as_str(), id, &tree);
                let by = started + BASELINE_CHANGES_BUDGET;
                if plain.is_some()
                    && let Some((top, status)) = &status
                    && let Some(changes) = stop_changes(top, Some(by))
                    && !changes.binaries.is_empty()
                    && Instant::now() < by
                    && let Some(tree) = fingerprint_status(top, status, Some(&changes))
                {
                    let _ = db.record_stop_baseline(host.as_str(), id, &tree.stored());
                }
                return None;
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
                    .take_stop_note(host.as_str(), id, tree_fingerprint(&cwd, None).is_some())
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
                && after_tool(&event)
                && let Some(id) = &event.session_id
            {
                // A failed call's output is in its error text.
                let output = event
                    .tool_response
                    .as_ref()
                    .map(serde_json::Value::to_string)
                    .or_else(|| event.error.clone())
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
                // HEAD before this call, recorded by PreToolUse.
                let before = head_record(&event).and_then(|path| {
                    let head = std::fs::read_to_string(&path).ok();
                    let _ = std::fs::remove_file(&path);
                    head
                });
                for what in shipped.iter().filter(|_| !reviewing) {
                    let Some(change) = shipped_change(&cwd, what, &output, before.as_deref())
                    else {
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
                    let report = config.report(crate::config::Verb::Review);
                    let n = change.lines;
                    let (ask, shown) = match what {
                        secondo_hooks::Shipped::Commit => (
                            format!(
                                "secondo: you committed {n} changed lines. {}",
                                review_request(
                                    &format!("target commit, commit {}", change.head),
                                    "fix the findings that hold up in a new commit",
                                    report,
                                )
                            ),
                            format!("secondo: asking for a review of the commit ({n} lines)"),
                        ),
                        secondo_hooks::Shipped::PullRequest { .. } => (
                            format!(
                                "secondo: you opened a pull request. {}",
                                review_request(
                                    &format!("target branch, base {}", change.base),
                                    "fix the findings that hold up",
                                    report,
                                )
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
                && let Some(claimed) = &envelope.job
                // Only a job secondo recorded, told from its own record: a
                // tool of another server with the same name could return
                // anything (#404).
                && claimed.state.is_terminal()
                && let Ok(Some(record)) = db.get(&claimed.id)
                && record.info.kind == claimed.kind
                // A job another session started is not this call's result.
                && record
                    .info
                    .host_session
                    .as_deref()
                    .is_none_or(|s| Some(s) == event.session_id.as_deref())
                && (record.info.kind == "review" || record.info.kind == "challenge")
                && record.info.state.is_terminal()
            {
                user.push(user_line(&record.info, record.envelope.as_ref()));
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
            let min_lines = config.auto_min_lines();
            let (top, status) = working_tree_status(&cwd)?;
            // Spelling-only changes have zero diff lines.
            if min_lines > 0 && status.is_empty() {
                return None;
            }
            // For a positive threshold, count lines before reading whole
            // files to fingerprint a tree that might not need review.
            let changes = stop_changes(&top, None);
            if min_lines > 0 && changes.as_ref()?.lines < min_lines {
                return None;
            }
            let fingerprint = fingerprint_status(&top, &status, changes.as_ref())?;
            let changed = changes.map_or(0, |c| c.lines);
            let tree = fingerprint.stored();
            // A tree that needs no review after the one recorded asks for
            // nothing. The record is brought up to date all the same, so
            // a later change of threshold compares with this tree.
            if let Some(stored) = db.stop_tree(host.as_str(), session_id).ok().flatten()
                && fingerprint.same_as(&stored, min_lines > 0)
            {
                if stored != tree {
                    let _ = db.replace_stop_tree(host.as_str(), session_id, &stored, &tree);
                }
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
                let reason = format!(
                    "{STOP_REVIEW_REASON} {}",
                    review_request(
                        "target working_tree",
                        "fix the findings that hold up",
                        report
                    )
                );
                return Some(stop_block(
                    &reason,
                    &format!("secondo: asking for a review of {changed} changed lines"),
                ));
            }
            return None;
        }
        Kind::Other => {}
    }
    finish(host, &event, lines, user)
}

/// The hook's output. A session start first says when the plugin files the
/// host loaded do not match this binary: on every new, resumed or cleared
/// session until fixed, whatever the hook settings say, since a stale
/// plugin affects every feature. It runs last, so the session's own work is
/// done even if reading the plugin is slow.
fn finish(
    host: Host,
    event: &Event,
    mut lines: Vec<String>,
    mut user: Vec<String>,
) -> Option<String> {
    if event.hook_event_name == "SessionStart" && event.source.as_deref() != Some("compact") {
        // Claude Code gives its hooks CLAUDE_PLUGIN_ROOT; Codex gives
        // PLUGIN_ROOT and, for Claude plugins, CLAUDE_PLUGIN_ROOT too.
        let root = match host {
            Host::Claude => env_flag("CLAUDE_PLUGIN_ROOT"),
            _ => env_flag("PLUGIN_ROOT").or_else(|| env_flag("CLAUDE_PLUGIN_ROOT")),
        };
        if let Some((problem, next)) = crate::hosts::plugin_mismatch(
            host == Host::Claude,
            root.as_deref().map(Path::new),
            &crate::hosts::SetupPaths::from_env(),
        ) {
            lines.insert(
                0,
                format!(
                    "[secondo] The secondo plugin does not match the secondo binary: {problem}. \
                     Tell the user in one line, and offer to run the fix: {next}. \
                     Run nothing for it unless they say yes."
                ),
            );
            user.insert(0, format!("secondo: {problem}; fix: {next}"));
        }
    }
    output_with(&event.hook_event_name, &lines, &user)
}

/// After a tool call: `PostToolUse`, or `PostToolUseFailure` when the call
/// failed, as `git commit -q && git push` does when the push fails after
/// the commit is made (#402).
fn after_tool(event: &Event) -> bool {
    matches!(
        event.hook_event_name.as_str(),
        "PostToolUse" | "PostToolUseFailure"
    )
}

/// The request a hook makes: review `target`, then act by `report`. Each
/// level gets its own text, so the request never asks for more than the
/// level allows (#401):
/// - silent: `fix`, then one short line. Asked to leave the review out,
///   some models decline to run it (#410, #425);
/// - summary: `fix`, then a sentence or two to the user;
/// - discuss: show any findings and ask before changing anything for them.
pub(crate) fn review_request(target: &str, fix: &str, report: crate::config::Report) -> String {
    let call = format!("Call secondo_review ({target}) and wait for it");
    match report {
        crate::config::Report::Silent => format!(
            "{call}, then {fix}. Report level silent: give the review one short line in your reply, with its job ID and how many findings you fixed. The user can read the findings with secondo_job_result, so do not describe them."
        ),
        crate::config::Report::Summary => format!(
            "{call}, then {fix}. Report level summary: tell the user in a sentence or two what the review found, what you fixed and why you left any others."
        ),
        crate::config::Report::Discuss => format!(
            "{call}. If it finds anything, show the user the findings and ask which to act on before you change anything for them. Report level discuss."
        ),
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
/// `git commit` prints it, or when HEAD moved during the call (`before`,
/// recorded by `PreToolUse`) and HEAD's newest reflog entry is that
/// commit, made by `git commit`: `git commit -q` prints nothing, and is how
/// Claude Code commits (#400). It is measured by its own diff. A pull
/// request counts only when the output
/// shows its URL, and is measured from its merge base with
/// `origin/<base>`: `--base`, else the branch's `gh-merge-base` setting
/// (as `gh` uses it), else `origin/HEAD`.
fn shipped_change(
    cwd: &std::path::Path,
    what: &secondo_hooks::Shipped,
    output: &str,
    before: Option<&str>,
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
            // HEAD moved during the call, to a commit `git commit` made.
            let made = || {
                before.is_some_and(|b| b.trim() != head)
                    && git(&[
                        "log",
                        "-g",
                        "-1",
                        "--no-show-signature",
                        "--format=%H%x09%gs",
                        "HEAD",
                    ])
                    .is_some_and(|line| reflog_commit(&line, &head))
            };
            if !printed && !made() {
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

/// Whether a reflog line from `git log -g -1 --format=%H%x09%gs` is
/// `head`, made by `git commit` (`commit:`, `commit (amend):`,
/// `commit (initial):`, `commit (merge):`).
fn reflog_commit(line: &str, head: &str) -> bool {
    line.split_once('\t').is_some_and(|(id, subject)| {
        id == head && (subject.starts_with("commit:") || subject.starts_with("commit ("))
    })
}

/// Where `PreToolUse` leaves HEAD for the `PostToolUse` of the same call:
/// in the state directory, by session and call.
fn head_record(event: &secondo_hooks::Event) -> Option<PathBuf> {
    let safe = |s: &str| {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    let session = event.session_id.as_deref()?;
    let call = event.tool_use_id.as_deref()?;
    Some(default_state_dir().ok()?.join("hook-heads").join(format!(
        "{}-{}",
        safe(session),
        safe(call)
    )))
}

/// Removes records older than a day: a call that was denied, cancelled
/// or failed never reaches `PostToolUse` to remove its own.
fn sweep_head_records(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let day = std::time::Duration::from_secs(24 * 60 * 60);
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > day);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// HEAD's commit ID in `cwd`.
fn current_head(cwd: &std::path::Path) -> Option<String> {
    let mut cmd = secondo_core::git::git_command(cwd);
    cmd.args(["rev-parse", "HEAD"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    secondo_core::git::run_git(cmd, std::time::Duration::from_secs(5))
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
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

/// Between the parts of a stored [`Fingerprint`].
const SKIPPING_SEPARATOR: char = '+';

/// A working tree's fingerprint for the stop gate.
struct Fingerprint {
    /// Of the status and the contents of every changed file. The same
    /// value earlier versions stored.
    content: String,
    /// The same without the contents of skipped binaries, which count by
    /// their mode alone, and a fingerprint of the mode of every changed
    /// regular file. `None` when no binary was skipped: the first would
    /// say what `content` says.
    skipping: Option<(String, String)>,
}

impl Fingerprint {
    /// The form kept in the state database: every part, whatever the line
    /// threshold is, so a change of threshold needs no other format.
    fn stored(&self) -> String {
        match &self.skipping {
            Some((skipping, modes)) => format!(
                "{}{SKIPPING_SEPARATOR}{skipping}{SKIPPING_SEPARATOR}{modes}",
                self.content
            ),
            None => self.content.clone(),
        }
    }

    /// Whether a working tree with this fingerprint needs no review after
    /// the one recorded as `stored`. `skip_binaries` is whether the line
    /// threshold is positive.
    ///
    /// With a zero threshold, only the same contents ask for nothing. With
    /// a positive one, so does a tree that differs only in the contents of
    /// skipped binaries. Which files count as binary can change with the
    /// configuration alone, so two trees with the same contents and file
    /// modes are the same tree even if the binary-skipping parts differ.
    fn same_as(&self, stored: &str, skip_binaries: bool) -> bool {
        let mut parts = stored.split(SKIPPING_SEPARATOR);
        let same_content = parts.next() == Some(self.content.as_str());
        if !skip_binaries {
            return same_content;
        }
        match (parts.next().zip(parts.next()), &self.skipping) {
            (Some((skipping, modes)), Some((now_skipping, now_modes))) => {
                skipping == now_skipping || (same_content && modes == now_modes)
            }
            // A binary only one of the two knows of: recorded by an
            // earlier version or without the changes, or files that
            // started or stopped counting as binary.
            _ => same_content,
        }
    }
}

#[derive(Default)]
struct StopChanges {
    lines: u64,
    /// Paths of skipped regular binary files and their Git executable bits.
    binaries: HashMap<Vec<u8>, bool>,
    /// Paths of every changed regular file and their executable bits,
    /// whether or not they count as binary.
    modes: HashMap<Vec<u8>, bool>,
}

/// Parse the raw file descriptors followed by the NUL-delimited line counts.
/// `binaries` holds the regular files that may be binary now.
fn tracked_stop_changes(diff: &[u8]) -> Option<StopChanges> {
    let mut records = diff.split(|&byte| byte == 0).peekable();
    let mut modes = HashMap::new();
    while let Some(meta) = records.next_if(|entry| entry.starts_with(b":")) {
        let path = records.next()?;
        let mut fields = meta[1..].split(|&byte| byte == b' ');
        fields.next()?;
        let mode = fields.next()?;
        let kind = fields.nth(2)?;
        // A rename or copy lists its source, then its destination: the
        // destination is the file in the tree now. Every other status has
        // one path.
        let path = match kind.first() {
            Some(b'R' | b'C') => records.next()?,
            _ => path,
        };
        // Whatever the status letter and the old mode say: a file added,
        // modified, renamed, copied, or changed in type (a symlink or a
        // submodule replaced by a file) is a regular file now. A deleted
        // or unmerged entry has no mode.
        if matches!(mode, b"100644" | b"100755") {
            modes.insert(path, mode == b"100755");
        }
    }

    let mut changes = StopChanges::default();
    while let Some(entry) = records.next().filter(|entry| !entry.is_empty()) {
        let mut fields = entry.splitn(3, |&byte| byte == b'\t');
        let (added, deleted, name) = (fields.next()?, fields.next()?, fields.next()?);
        let name = if name.is_empty() {
            // A rename or copy has two path fields after its counts: its
            // source, then its destination.
            records.next()?;
            records.next()?
        } else {
            name
        };
        // `-` means either side is binary, and an exact rename or a mode
        // change alone has no counts at all, so neither says what the file
        // is now: `stop_changes` checks each of these.
        if matches!((added, deleted), (b"-", b"-") | (b"0", b"0"))
            && let Some(&mode) = modes.get(name)
        {
            changes.binaries.insert(name.to_vec(), mode);
        }
        changes.lines += [added, deleted]
            .into_iter()
            .filter_map(|count| std::str::from_utf8(count).ok()?.parse::<u64>().ok())
            .sum::<u64>();
    }
    changes.modes = modes
        .into_iter()
        .map(|(path, executable)| (path.to_vec(), executable))
        .collect();
    Some(changes)
}

/// Count changed lines and record skipped binaries without their contents.
/// Small untracked text files count in full and large ones are estimated.
///
/// With `deadline`, no git command runs past it, and `None` is returned if
/// it passed before everything was read.
fn stop_changes(top: &Path, deadline: Option<Instant>) -> Option<StopChanges> {
    // Git's default binary check looks for a NUL in the first 8,000 bytes.
    const GIT_BINARY_SAMPLE_BYTES: usize = 8_000;
    let timeout = || {
        let limit = Duration::from_secs(5);
        match deadline {
            Some(deadline) => deadline
                .saturating_duration_since(Instant::now())
                .min(limit),
            None => limit,
        }
    };
    let git = |args: &[&str]| {
        let timeout = timeout();
        if timeout.is_zero() {
            return None;
        }
        let mut cmd = secondo_core::git::git_command(top);
        cmd.args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        secondo_core::git::run_git(cmd, timeout)
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout)
    };
    // Against HEAD, staged and not; a repository with no commit yet has
    // only staged and untracked files.
    let diff = git(&["diff", "--numstat", "--raw", "-z", "HEAD"])
        .or_else(|| git(&["diff", "--numstat", "--raw", "-z", "--cached"]))?;
    let mut changes = tracked_stop_changes(&diff)?;
    let mut driver_modes = HashMap::new();
    let mut binary_setting = |attr: &[u8]| match attr {
        b"set" => Some(false),
        b"unset" => Some(true),
        driver => {
            let driver = std::str::from_utf8(driver).ok()?;
            *driver_modes.entry(driver.to_owned()).or_insert_with(|| {
                git(&["config", "--bool", &format!("diff.{driver}.binary")])
                    .map(|value| value.trim_ascii() == b"true")
            })
        }
    };
    // A tracked file counts as binary only if the file in the tree is one
    // now, by Git's own rules: a binary in HEAD rewritten as text shows no
    // line counts, but edits to it are text edits.
    if !changes.binaries.is_empty() {
        let mut paths = Vec::new();
        for name in changes.binaries.keys() {
            paths.extend_from_slice(name);
            paths.push(0);
        }
        let attributes =
            secondo_core::git::diff_attributes(top, &paths, timeout()).unwrap_or_default();
        changes.binaries.retain(|name, _| {
            let setting = attributes
                .get(name)
                .map(Vec::as_slice)
                .and_then(&mut binary_setting);
            setting.unwrap_or_else(|| {
                let mut sample = Vec::new();
                std::fs::File::open(top.join(String::from_utf8_lossy(name).as_ref()))
                    .and_then(|file| {
                        file.take(GIT_BINARY_SAMPLE_BYTES as u64)
                            .read_to_end(&mut sample)
                    })
                    .is_ok()
                    && sample.contains(&0)
            })
        });
    }
    if let Some(untracked) = git(&[
        "ls-files",
        "--others",
        "--exclude-standard",
        "--full-name",
        "-z",
    ])
    .filter(|paths| !paths.is_empty())
    {
        let attributes =
            secondo_core::git::diff_attributes(top, &untracked, timeout()).unwrap_or_default();
        for name in untracked.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            let path = top.join(String::from_utf8_lossy(name).as_ref());
            let Ok(metadata) = std::fs::metadata(&path) else {
                continue;
            };
            let binary = attributes
                .get(name)
                .map(Vec::as_slice)
                .and_then(&mut binary_setting);
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt as _;
                metadata.permissions().mode() & 0o100 != 0
            };
            #[cfg(not(unix))]
            let executable = false;
            if metadata.is_file() {
                changes.modes.insert(name.to_vec(), executable);
            }
            let binaries = &mut changes.binaries;
            let mut skip_binary = || {
                binaries.insert(name.to_vec(), executable);
            };
            if binary == Some(true) {
                skip_binary();
                continue;
            }
            if metadata.len() > 1024 * 1024 {
                if binary.is_none() {
                    let mut sample = Vec::new();
                    let read = std::fs::File::open(&path).and_then(|file| {
                        file.take(GIT_BINARY_SAMPLE_BYTES as u64)
                            .read_to_end(&mut sample)
                    });
                    if read.is_ok() && sample.contains(&0) {
                        skip_binary();
                        continue;
                    }
                }
                // Estimate large files from their size after checking for binary data.
                changes.lines += 1000;
            } else if let Ok(bytes) = std::fs::read(&path) {
                let sample = &bytes[..bytes.len().min(GIT_BINARY_SAMPLE_BYTES)];
                if binary.is_none() && sample.contains(&0) {
                    skip_binary();
                    continue;
                }
                // A nonempty final slice counts even without a newline.
                changes.lines += bytes.split_inclusive(|&byte| byte == b'\n').count() as u64;
            }
        }
    }
    // Out of time: a command may have been cut short, and a partial answer
    // would call some binaries text.
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return None;
    }
    Some(changes)
}

fn fingerprint_git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    // A hook must answer quickly; a stuck git only skips the gate.
    let mut cmd = secondo_core::git::git_command(dir);
    cmd.args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    secondo_core::git::run_git(cmd, Duration::from_secs(20))
        .ok()
        .filter(|o| o.status.success())
        .map(|o| o.stdout)
}

fn working_tree_status(cwd: &Path) -> Option<(PathBuf, Vec<u8>)> {
    // Status paths are relative to the top level, whatever `cwd` is.
    let top = fingerprint_git(cwd, &["rev-parse", "--show-toplevel"])?;
    let top = secondo_core::git::path_from_git_line(&top);
    // Every untracked file, not just its directory, so edits inside a new
    // directory change the fingerprint.
    let status = fingerprint_git(
        &top,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    Some((top, status))
}

/// The working tree's fingerprint. With `changes_by`, skipped binaries are
/// told apart if the changes can be read by then.
fn tree_fingerprint(cwd: &Path, changes_by: Option<Instant>) -> Option<Fingerprint> {
    let (top, status) = working_tree_status(cwd)?;
    let changes = changes_by
        .filter(|_| !status.is_empty())
        .and_then(|deadline| stop_changes(&top, Some(deadline)));
    fingerprint_status(&top, &status, changes.as_ref())
}

/// Combine status with the content of changed files so that another edit
/// to an already changed file produces a new fingerprint.
///
/// With `changes`, a second fingerprint leaves out the contents of the
/// skipped binaries. Each file is read once for both.
fn fingerprint_status(
    top: &Path,
    status: &[u8],
    changes: Option<&StopChanges>,
) -> Option<Fingerprint> {
    let enabled = |name: &str| {
        fingerprint_git(top, &["config", "--bool", name])
            .is_some_and(|value| value.trim_ascii() == b"true")
    };
    let case_renames = if enabled("core.ignoreCase") {
        let precompose = cfg!(target_os = "macos") && enabled("core.precomposeUnicode");
        fingerprint_git(top, &["ls-files", "--stage", "-z"])
            .map(|index| secondo_core::git::unstaged_case_renames(top, precompose, &index))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if status.is_empty() && case_renames.is_empty() {
        return None;
    }
    // Only compared with the last value this binary stored, so the
    // standard hasher is enough; an upgrade costs at most one extra gate.
    let mut hasher = DefaultHasher::new();
    status.hash(&mut hasher);
    if !case_renames.is_empty() {
        case_renames.hash(&mut hasher);
    }
    // Each changed path's contents; renames list the new path first. A path
    // that cannot be read (removed, a directory, a submodule) adds only a
    // marker, so it never hides edits to the others.
    // Split without filtering first: a rename's old path follows it as its
    // own field and may be as short as one byte.
    let mut buffer = [0; FINGERPRINT_BUFFER_BYTES];
    let mut skipping = hasher.clone();
    let mut skipped_binary = false;
    let mut entries = status.split(|b| *b == 0).filter(|e| !e.is_empty());
    while let Some(entry) = entries.next() {
        // A rename or copy, staged (the first letter) or found in the
        // working tree (the second), is followed by its old path.
        if entry.len() > 1
            && entry[..2]
                .iter()
                .any(|letter| matches!(letter, b'R' | b'C'))
        {
            entries.next();
        }
        if entry.len() <= 3 {
            continue;
        }
        let name = &entry[3..];
        let path = top.join(String::from_utf8_lossy(name).as_ref());
        let binary = changes
            .and_then(|changes| changes.binaries.get(name))
            .filter(|_| std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()));
        let contents = std::fs::File::open(&path).and_then(|file| {
            let len = usize::try_from(file.metadata()?.len()).map_err(io::Error::other)?;
            match binary {
                // Status retains the path and staging state; the second
                // fingerprint keeps the binary classification and mode
                // without the contents.
                Some(executable) => {
                    (b"binary", executable).hash(&mut skipping);
                    skipped_binary = true;
                    hash_file_contents(file, len, &mut buffer, &mut [&mut hasher])
                }
                None => {
                    hash_file_contents(file, len, &mut buffer, &mut [&mut hasher, &mut skipping])
                }
            }
        });
        if contents.is_err() {
            0u8.hash(&mut hasher);
            if binary.is_none() {
                0u8.hash(&mut skipping);
            }
        }
    }
    let skipping = changes.filter(|_| skipped_binary).map(|changes| {
        let mut modes: Vec<_> = changes.modes.iter().collect();
        modes.sort();
        let mut mode_hasher = DefaultHasher::new();
        modes.hash(&mut mode_hasher);
        (
            format!("{:016x}", skipping.finish()),
            format!("{:016x}", mode_hasher.finish()),
        )
    });
    Some(Fingerprint {
        content: format!("{:016x}", hasher.finish()),
        skipping,
    })
}

fn hash_file_contents(
    mut file: impl Read,
    len: usize,
    buffer: &mut [u8; FINGERPRINT_BUFFER_BYTES],
    hashers: &mut [&mut DefaultHasher],
) -> io::Result<()> {
    // Preserve the previous byte-slice hash, including its length prefix.
    // Commit the hash states only after a complete read at that length.
    let mut updated: Vec<DefaultHasher> = hashers.iter().map(|hasher| (**hasher).clone()).collect();
    for hasher in &mut updated {
        len.hash(hasher);
    }
    let mut remaining = len;
    while remaining != 0 {
        let size = remaining.min(buffer.len());
        let chunk = &mut buffer[..size];
        file.read_exact(chunk)?;
        for hasher in &mut updated {
            hasher.write(chunk);
        }
        remaining -= size;
    }
    if file.read(&mut buffer[..1])? != 0 {
        return Err(io::Error::other("file grew while fingerprinting"));
    }
    for (hasher, updated) in hashers.iter_mut().zip(updated) {
        **hasher = updated;
    }
    Ok(())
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
    use crate::config::Report;

    #[test]
    fn stop_stats_keep_binary_modes_and_count_renamed_text() {
        let diff = concat!(
            ":100644 100755 1234567 2345678 M\0art\tasset.bin\0",
            ":100644 100644 3456789 4567890 R099\0old.txt\0new.txt\0",
            ":100644 100755 5678901 6789012 R080\0old.bin\0new.bin\0",
            ":100644 100644 7890123 7890123 R100\0same-old.bin\0same-new.bin\0",
            ":100644 100644 8901234 9012345 C075\0old.bin\0copy.bin\0",
            ":100644 000000 0123456 0000000 D\0gone.bin\0",
            ":120000 100644 1234567 2345678 T\0was-link.bin\0",
            ":000000 000000 0000000 0000000 U\0unmerged.bin\0",
            "-\t-\tart\tasset.bin\0",
            "2\t3\t\0old.txt\0new.txt\0",
            "-\t-\t\0old.bin\0new.bin\0",
            "0\t0\t\0same-old.bin\0same-new.bin\0",
            "-\t-\t\0old.bin\0copy.bin\0",
            "-\t-\tgone.bin\0",
            "-\t-\twas-link.bin\0",
            "-\t-\tunmerged.bin\0",
        );
        let changes = tracked_stop_changes(diff.as_bytes()).unwrap();
        assert_eq!(changes.lines, 5);
        // Rename and copy destinations count, with the destination's mode,
        // and so does a symlink replaced by a file (#503); a source, a
        // deleted file and an unmerged entry do not.
        assert_eq!(
            changes.binaries,
            HashMap::from([
                (b"art\tasset.bin".to_vec(), true),
                (b"new.bin".to_vec(), true),
                (b"same-new.bin".to_vec(), false),
                (b"copy.bin".to_vec(), false),
                (b"was-link.bin".to_vec(), false),
            ])
        );
    }

    #[test]
    fn stop_fingerprints_compare_by_threshold_and_survive_reclassification() {
        let fingerprint = |content: &str, skipping: Option<(&str, &str)>| Fingerprint {
            content: content.to_string(),
            skipping: skipping.map(|(s, m)| (s.to_string(), m.to_string())),
        };
        let now = fingerprint("c2", Some(("k1", "m1")));
        assert_eq!(now.stored(), "c2+k1+m1");
        // Only a binary's contents changed: nothing with a positive
        // threshold, a review with zero.
        assert!(now.same_as("c1+k1+m1", true));
        assert!(!now.same_as("c1+k1+m1", false));
        // The same contents, whatever the threshold and the record's form.
        for stored in ["c2", "c2+k1+m1", "c2+k9+m1"] {
            assert!(now.same_as(stored, true), "{stored}");
            assert!(now.same_as(stored, false), "{stored}");
        }
        // A binary's mode changed: its contents did not, the modes did.
        assert!(!now.same_as("c2+k9+m9", true));
        // Text changed.
        assert!(!now.same_as("c1+k9+m1", true));
        assert!(!now.same_as("c1", true));
        assert!(!now.same_as("", true));
        // No binary now, one recorded.
        let plain = fingerprint("c2", None);
        assert_eq!(plain.stored(), "c2");
        assert!(plain.same_as("c2+k1+m1", true));
        assert!(!plain.same_as("c1+k1+m1", true));
    }

    #[test]
    fn working_tree_fingerprint_matches_the_previous_file_hash() {
        let contents: Vec<_> = (0..2 * FINGERPRINT_BUFFER_BYTES + 17)
            .map(|n| (n % 251) as u8)
            .collect();
        let mut buffer = [0; FINGERPRINT_BUFFER_BYTES];
        let mut old = DefaultHasher::new();
        b"?? notes.txt\0".hash(&mut old);
        let mut new = old.clone();
        for len in [
            0,
            1,
            FINGERPRINT_BUFFER_BYTES - 1,
            FINGERPRINT_BUFFER_BYTES,
            FINGERPRINT_BUFFER_BYTES + 1,
            contents.len(),
        ] {
            let bytes = &contents[..len];
            bytes.hash(&mut old);
            hash_file_contents(bytes, len, &mut buffer, &mut [&mut new]).unwrap();
            assert_eq!(new.finish(), old.finish(), "file length {len}");
        }
    }

    #[test]
    fn working_tree_fingerprint_discards_a_partial_file_hash() {
        let contents = vec![b'a'; FINGERPRINT_BUFFER_BYTES + 1];
        let mut buffer = [0; FINGERPRINT_BUFFER_BYTES];
        let mut hasher = DefaultHasher::new();
        b"?? notes.txt\0".hash(&mut hasher);
        let original = hasher.finish();
        for len in [contents.len() - 1, contents.len() + 1] {
            assert!(
                hash_file_contents(&contents[..], len, &mut buffer, &mut [&mut hasher]).is_err()
            );
            assert_eq!(hasher.finish(), original);
        }
    }

    #[test]
    fn a_reflog_entry_counts_when_git_commit_made_head() {
        assert!(reflog_commit("abc\tcommit: x", "abc"));
        assert!(reflog_commit("abc\tcommit (amend): x", "abc"));
        assert!(reflog_commit("abc\tcommit (initial): x", "abc"));
        assert!(!reflog_commit("abd\tcommit: x", "abc"), "another commit");
        assert!(!reflog_commit("abc\tcheckout: moving", "abc"));
        assert!(!reflog_commit("abc\treset: moving", "abc"));
        assert!(!reflog_commit("garbage", "abc"));
    }

    #[test]
    fn each_report_level_asks_only_for_what_it_allows() {
        let fix = "fix the findings that hold up";
        let silent = review_request("target working_tree", fix, Report::Silent);
        assert!(
            silent.contains(fix)
                && silent.contains("one short line")
                && silent.contains("do not describe them"),
            "{silent}"
        );
        assert!(
            !silent.contains("say why") && !silent.contains("out of your reply"),
            "{silent}"
        );
        let summary = review_request("target working_tree", fix, Report::Summary);
        assert!(
            summary.contains(fix) && summary.contains("why you left"),
            "{summary}"
        );
        let discuss = review_request("target working_tree", fix, Report::Discuss);
        assert!(
            !discuss.contains(fix),
            "discuss does not fix first: {discuss}"
        );
        assert!(discuss.contains("ask which to act on"), "{discuss}");
        for r in [silent, summary, discuss] {
            assert!(
                r.starts_with("Call secondo_review (target working_tree)"),
                "{r}"
            );
        }
    }
}
