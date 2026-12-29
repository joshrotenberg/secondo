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
        // A review result is also read for the stop gate, which then
        // does not ask for that review again (#592).
        Kind::Inbox => {
            inbox_on
                || noting
                || (host == Host::Claude
                    && after_tool(&event)
                    && config.trigger() != crate::config::Trigger::Manual)
                || (host == Host::Claude && stop_mode != StopReview::Off && result_tool(&event))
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
                    // A review of this commit, or of this branch from the
                    // same merge base, whose result this session already
                    // got (#592). Before the slot below, which it leaves
                    // as it was.
                    let target = match what {
                        secondo_hooks::Shipped::Commit => commit_target(&change.head),
                        secondo_hooks::Shipped::PullRequest { .. } => {
                            branch_target(&change.head, &change.merge_base)
                        }
                    };
                    if db.reviewed(host.as_str(), id, &target).unwrap_or(false) {
                        continue;
                    }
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
            if result_tool(&event)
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
                if inbox_on {
                    user.push(user_line(&record.info, record.envelope.as_ref()));
                }
                // The session now has a completed review's result: its
                // hooks do not ask for a review of the same target again
                // (#592). What the review covered is read from secondo's
                // own record of the job, never from the tool's response.
                if let Some(id) = &event.session_id
                    && let Some(target) = reviewed_target(&record)
                {
                    let _ = db.record_reviewed(host.as_str(), id, target, now);
                }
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
            let changed = changes.as_ref().map_or(0, |c| c.lines);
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
            // A review of exactly this tree whose result this session
            // already got (#592). The gate's own record is left as it was.
            // The target is made from the fingerprint and the changes
            // this gate has just computed, and takes one more git call,
            // made only for a session that has such a review.
            if db
                .reviewed_any(host.as_str(), session_id, TREE_PREFIX)
                .unwrap_or(false)
                && let Some(changes) = changes
                && let Some(state) = tree_state(top.clone(), status.clone(), changes)
                && state.tree == tree
                && db
                    .reviewed(host.as_str(), session_id, &state.target)
                    .unwrap_or(false)
            {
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

/// A `PostToolUse` of a secondo tool that returns a review or challenge.
fn result_tool(event: &Event) -> bool {
    event.hook_event_name == "PostToolUse"
        && event.tool_name.as_deref().is_some_and(|t| {
            ["secondo_review", "secondo_challenge", "secondo_job_result"]
                .iter()
                .any(|n| t.ends_with(n))
        })
}

/// The result field that names what a review covered.
pub(crate) const COVERS: &str = "covers";

/// What a recorded job reviewed, when it is a review that completed with
/// findings. A failed, cancelled or timed out review covered nothing, and
/// neither did one whose output could not be read as findings.
fn reviewed_target(record: &secondo_core::db::JobRecord) -> Option<&str> {
    if record.info.kind != "review" || record.info.state != secondo_core::JobState::Completed {
        return None;
    }
    let envelope = record.envelope.as_ref().filter(|e| e.ok)?;
    let result = envelope.result.as_ref()?;
    result.get("findings")?.as_array()?;
    // The reviewer said it left files out, in part or whole.
    match result.get("coverage_gaps") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Array(gaps)) if gaps.is_empty() => {}
        Some(_) => return None,
    }
    // Secondo left files out, or cut the diff. The review does not name a
    // target then; checked here too, from the same record.
    let coverage = result.get("coverage")?;
    if coverage.get("truncated")?.as_bool()?
        || !coverage.get("files_skipped")?.as_array()?.is_empty()
    {
        return None;
    }
    result.get(COVERS)?.as_str()
}

/// How a working-tree review target starts.
const TREE_PREFIX: &str = "tree:";

/// The working tree of one repository at one moment, as a review target.
/// Built only from input that was read whole and is of the usual kind;
/// anything else names no target, so a review of it is asked for again.
pub(crate) struct TreeState {
    top: PathBuf,
    /// `git status --porcelain=v1 -z --untracked-files=all`.
    status: Vec<u8>,
    /// What the Stop hook stores for this tree: [`fingerprint_status`] of
    /// `status` with `changes`, in its stored form.
    tree: String,
    /// The changes the fingerprint was made with, as the Stop hook reads
    /// them: which files are skipped as binary, and the file modes.
    changes: StopChanges,
    /// HEAD's commit.
    head: String,
    /// [`path_kinds`] of `status`, as read once for `target`.
    kinds: Vec<u8>,
    /// The target: equal for two moments only when the repository, HEAD,
    /// the index, and the paths, types, modes and bytes of the changed
    /// files are all equal.
    pub(crate) target: String,
}

/// A changed path that is missing, as a deleted file is.
const KIND_MISSING: u8 = 0;
/// A changed path that is an executable regular file.
const KIND_EXECUTABLE: u8 = 1;
/// A changed path that is a regular file.
const KIND_FILE: u8 = 2;

/// The state of the working tree at `cwd`, or `None` when it is clean, git
/// fails, or anything in it is not of the usual kind. The Stop hook
/// builds its own from the status it gates on, through [`tree_state`].
pub(crate) fn working_tree_state(cwd: &Path) -> Option<TreeState> {
    let (top, status) = working_tree_status(cwd)?;
    // As the Stop hook reads them. Unread, the hook would compute another
    // fingerprint, or none.
    let changes = stop_changes(&top, None)?;
    tree_state(top, status, changes)
}

/// [`TreeState`] for a status. The stop gate's fingerprint has the status
/// letters and the bytes of the changed files. This adds what it leaves
/// out and a review's diff depends on: HEAD, what is staged, and file
/// modes, from `git status --porcelain=v2`, and the type and executable
/// bit of each changed path, which that leaves out for an untracked file.
///
/// `None`, so that nothing is recorded or skipped, for anything read in
/// part or out of the ordinary:
/// - no commit yet, a merge conflict, a submodule, or an unstaged
///   case-only rename;
/// - a path, or the repository's own, that is not valid UTF-8, since it
///   could not be told from another after conversion;
/// - a changed path that is not a regular file, unless it is missing and
///   the status says deleted;
/// - a changed file that could not be read to its end;
/// - a conversion between the files and what git stages ([`may_convert`]).
fn tree_state(top: PathBuf, status: Vec<u8>, changes: StopChanges) -> Option<TreeState> {
    let top_text = top.to_str()?.to_string();
    let paths = status_paths(&status);
    if paths.iter().any(|(_, path, from)| {
        std::str::from_utf8(path).is_err()
            || from.is_some_and(|from| std::str::from_utf8(from).is_err())
    }) {
        return None;
    }
    let (fingerprint, detail) = fingerprint_at(&top, &status, Some(&changes), &top)?;
    let tree = fingerprint.stored();
    if detail.case_renames {
        return None;
    }
    let kinds = path_kinds(&status, &top);
    for ((letters, path, _), kind) in paths.iter().zip(&kinds) {
        let unread = detail.unread.iter().any(|p| p == path);
        let usual = match *kind {
            KIND_FILE | KIND_EXECUTABLE => !unread,
            // Deleted in the index or the working tree.
            KIND_MISSING => letters.contains(&b'D'),
            _ => false,
        };
        if !usual {
            return None;
        }
    }
    if may_convert(&top, &paths) {
        return None;
    }

    let v2 = fingerprint_git(
        &top,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
        ],
    )?;
    let mut hasher = DefaultHasher::new();
    let mut head = None;
    let mut records = v2.split(|b| *b == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        if let Some(oid) = record.strip_prefix(b"# branch.oid ") {
            // `(initial)` before the first commit: a snapshot then has no
            // commit to be checked against.
            if head.is_some() || oid == b"(initial)" {
                return None;
            }
            head = Some(std::str::from_utf8(oid).ok()?.to_string());
            record.hash(&mut hasher);
        } else if record.starts_with(b"# ") {
            // The branch name and its upstream: a fetch changes them, and
            // no review depends on them.
        } else if record.starts_with(b"? ") {
            record.hash(&mut hasher);
        } else if record.starts_with(b"1 ") || record.starts_with(b"2 ") {
            // `<type> <XY> <sub> ...`: `N...` is not a submodule.
            if record.get(5..10) != Some(b"N... ") {
                return None;
            }
            record.hash(&mut hasher);
            // A rename or copy is followed by the path it came from.
            if record.starts_with(b"2 ") {
                records.next()?.hash(&mut hasher);
            }
        } else {
            // Unmerged (`u`), or a kind this does not know.
            return None;
        }
    }
    let head = head?;
    kinds.hash(&mut hasher);
    let target = format!("{TREE_PREFIX}{}:{:016x}:{top_text}", tree, hasher.finish(),);
    Some(TreeState {
        top,
        status,
        tree,
        changes,
        head,
        kinds,
        target,
    })
}

/// Whether git may stage something other than the bytes of the files at
/// `paths`, or that cannot be told: `core.autocrlf` is anything but
/// `false`, or a path has an end-of-line, filter, ident or encoding
/// attribute. The target is made from the bytes of the files, so with a
/// conversion the same bytes and status can stand for another diff: a
/// change of `core.autocrlf` alone changes what a review is shown (#592).
fn may_convert(top: &Path, paths: &[StatusPath<'_>]) -> bool {
    /// The most path bytes given to one `git check-attr`, to stay under
    /// the command-line limit.
    const PATH_BYTES_PER_CALL: usize = 8_000;
    let autocrlf = fingerprint_git(
        top,
        &["config", "--default", "false", "--get", "core.autocrlf"],
    );
    if autocrlf.is_none_or(|value| value.trim_ascii() != b"false") {
        return true;
    }
    // Valid UTF-8, as `tree_state` has checked; a path that is not counts
    // as converted.
    let Ok(names) = paths
        .iter()
        .map(|(_, path, _)| std::str::from_utf8(path))
        .collect::<Result<Vec<&str>, _>>()
    else {
        return true;
    };
    let mut at = 0;
    while at < names.len() {
        let mut args = vec![
            "check-attr",
            "-z",
            "text",
            "crlf",
            "eol",
            "filter",
            "ident",
            "working-tree-encoding",
            "--",
        ];
        let mut bytes = 0;
        while at < names.len() && (bytes == 0 || bytes + names[at].len() < PATH_BYTES_PER_CALL) {
            bytes += names[at].len() + 1;
            args.push(names[at]);
            at += 1;
        }
        let Some(out) = fingerprint_git(top, &args) else {
            return true;
        };
        // `<path> NUL <attribute> NUL <value> NUL`, once for each pair.
        let fields: Vec<&[u8]> = out.split(|b| *b == 0).collect();
        let answers = fields.len().saturating_sub(1) / 3;
        if fields.len() % 3 != 1 || answers != (args.len() - 9) * 6 {
            return true;
        }
        for answer in fields.chunks(3).filter(|answer| answer.len() == 3) {
            // `-text` says no conversion; anything else that is set, or
            // set to a value, may be one.
            let plain = answer[2] == b"unspecified"
                || (answer[2] == b"unset" && matches!(answer[1], b"text" | b"crlf"));
            if !plain {
                return true;
            }
        }
    }
    false
}

impl TreeState {
    /// Whether the review snapshot `snapshot`, checked out at `worktree`
    /// and diffed against `base`, holds exactly this state: the same base,
    /// the same set of changed paths, and for each the same type, mode and
    /// bytes. A review covers the working tree only then. The snapshot is
    /// compared itself, since the tree can change and change back around
    /// the moment it is taken, and with the values `target` was made
    /// from, never with the tree read again.
    pub(crate) fn is_snapshot(&self, worktree: &Path, base: &str, snapshot: &str) -> bool {
        if self.head != base {
            return false;
        }
        let Some((fingerprint, _)) =
            fingerprint_at(&self.top, &self.status, Some(&self.changes), worktree)
        else {
            return false;
        };
        // A file missing from the checkout is one the status says is
        // deleted: its kind is the same as the one captured.
        if fingerprint.stored() != self.tree || path_kinds(&self.status, worktree) != self.kinds {
            return false;
        }
        let Some(changed) = fingerprint_git(
            &self.top,
            &[
                "diff",
                "--name-only",
                "--no-renames",
                "-z",
                base,
                snapshot,
                "--",
            ],
        ) else {
            return false;
        };
        let mut in_snapshot: Vec<&[u8]> = changed
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .collect();
        let mut in_status: Vec<&[u8]> = status_paths(&self.status)
            .into_iter()
            .flat_map(|(_, path, from)| std::iter::once(path).chain(from))
            .collect();
        in_snapshot.sort_unstable();
        in_snapshot.dedup();
        in_status.sort_unstable();
        in_status.dedup();
        in_snapshot == in_status
    }
}

/// One entry of a status listing: its two status letters, its path and,
/// for a rename or copy, the path it came from.
type StatusPath<'a> = (&'a [u8], &'a [u8], Option<&'a [u8]>);

/// What a `git status --porcelain=v1 -z` listing names: each entry's two
/// status letters and path and, for a rename or copy, the path it came
/// from.
fn status_paths(status: &[u8]) -> Vec<StatusPath<'_>> {
    let mut paths = Vec::new();
    let mut entries = status.split(|b| *b == 0).filter(|e| !e.is_empty());
    while let Some(entry) = entries.next() {
        let from = if entry.len() > 1 && (entry[0] == b'R' || entry[0] == b'C') {
            entries.next()
        } else {
            None
        };
        if entry.len() > 3 {
            paths.push((&entry[..2], &entry[3..], from));
        }
    }
    paths
}

/// The type and executable bit of each path `status` names, under `root`.
/// No link is followed and nothing is opened.
fn path_kinds(status: &[u8], root: &Path) -> Vec<u8> {
    status_paths(status)
        .into_iter()
        .map(|(_, path, _)| {
            let path = root.join(String::from_utf8_lossy(path).as_ref());
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return KIND_MISSING,
                // There, and not to be looked at.
                Err(_) => return 6,
            };
            let kind = metadata.file_type();
            #[cfg(unix)]
            let executable = kind.is_file()
                && std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o100 != 0;
            #[cfg(not(unix))]
            let executable = false;
            match (kind.is_file(), kind.is_symlink(), kind.is_dir()) {
                (true, _, _) if executable => KIND_EXECUTABLE,
                (true, _, _) => KIND_FILE,
                (_, true, _) => 3,
                (_, _, true) => 4,
                _ => 5,
            }
        })
        .collect()
}

/// A commit, by its full ID, as a review target.
pub(crate) fn commit_target(commit: &str) -> String {
    format!("commit:{commit}")
}

/// The commits from `merge_base` to `head`, by full ID, as a review target.
pub(crate) fn branch_target(head: &str, merge_base: &str) -> String {
    format!("branch:{head}:{merge_base}")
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
    /// For a pull request, the merge base of HEAD and `base`.
    merge_base: String,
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
                merge_base: String::new(),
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
                merge_base,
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
            // Only a regular file is read: a link is not followed, and a
            // link to a FIFO would block the read.
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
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
    fingerprint_at(top, status, changes, top).map(|(fingerprint, _)| fingerprint)
}

/// What went into a fingerprint other than whole files.
struct Unusual {
    /// The paths that could not be read to their end, each hashed as a
    /// marker only.
    unread: Vec<Vec<u8>>,
    /// Whether there are unstaged case-only renames.
    case_renames: bool,
}

/// [`fingerprint_status`], reading the changed files under `root`: the
/// repository itself, or a checkout of a snapshot of it.
fn fingerprint_at(
    top: &Path,
    status: &[u8],
    changes: Option<&StopChanges>,
    root: &Path,
) -> Option<(Fingerprint, Unusual)> {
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
    let mut unread = Vec::new();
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
        let path = root.join(String::from_utf8_lossy(name).as_ref());
        let binary = changes
            .and_then(|changes| changes.binaries.get(name))
            .filter(|_| std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()));
        let contents = open_path(&path).and_then(|opened| match (opened, binary) {
            (Opened::Link(target), _) => {
                for hasher in [&mut hasher, &mut skipping] {
                    1u8.hash(hasher);
                    target.as_os_str().as_encoded_bytes().hash(hasher);
                }
                Ok(())
            }
            // Status retains the path and staging state; the second
            // fingerprint keeps the binary classification and mode
            // without the contents.
            (Opened::File(file, len), Some(executable)) => {
                (b"binary", executable).hash(&mut skipping);
                skipped_binary = true;
                hash_file_contents(file, len, &mut buffer, &mut [&mut hasher])
            }
            (Opened::File(file, len), None) => {
                hash_file_contents(file, len, &mut buffer, &mut [&mut hasher, &mut skipping])
            }
        });
        if contents.is_err() {
            0u8.hash(&mut hasher);
            if binary.is_none() {
                0u8.hash(&mut skipping);
            }
            unread.push(name.to_vec());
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
    Some((
        Fingerprint {
            content: format!("{:016x}", hasher.finish()),
            skipping,
        },
        Unusual {
            unread,
            case_renames: !case_renames.is_empty(),
        },
    ))
}

/// What git would record for a path: a regular file, open, with its
/// length, or a symbolic link's target.
enum Opened {
    File(std::fs::File, usize),
    Link(PathBuf),
}

/// Open `path` to hash what git would record for it. A link is not
/// followed and nothing but a regular file is opened: a link to a FIFO,
/// or a FIFO, would block the open for good, in a hook until its time cap
/// and in the server with no cap at all.
fn open_path(path: &Path) -> io::Result<Opened> {
    let kind = std::fs::symlink_metadata(path)?.file_type();
    if kind.is_symlink() {
        return std::fs::read_link(path).map(Opened::Link);
    }
    if !kind.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let len = usize::try_from(metadata.len()).map_err(io::Error::other)?;
    Ok(Opened::File(file, len))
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

    fn test_git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A review covers the working tree only when its snapshot holds
    /// exactly the tree: also when the tree changed and changed back around
    /// the moment the snapshot was taken (#592).
    #[test]
    fn a_tree_is_a_snapshot_only_when_the_snapshot_holds_exactly_it() {
        use secondo_core::git::{Target, prepare};

        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        test_git(&work, &["init", "-q", "-b", "main"]);
        test_git(&work, &["config", "core.autocrlf", "false"]);
        std::fs::write(work.join("notes.txt"), "one\n").unwrap();
        std::fs::write(work.join("old.txt"), "old\n").unwrap();
        test_git(&work, &["add", "-A"]);
        test_git(&work, &["commit", "-q", "-m", "first"]);
        std::fs::write(work.join("notes.txt"), "two\n").unwrap();
        std::fs::write(work.join("new.txt"), "new\n").unwrap();
        std::fs::remove_file(work.join("old.txt")).unwrap();

        let mut count = 0;
        let mut snapshot = || {
            count += 1;
            let scratch = dir.path().join(format!("scratch-{count}"));
            std::fs::create_dir_all(&scratch).unwrap();
            let worktree = dir.path().join(format!("snapshot-{count}"));
            prepare(&work, &Target::WorkingTree, &scratch, &worktree, u64::MAX).unwrap()
        };
        let state = || working_tree_state(&work).unwrap();
        let holds = |p: &secondo_core::git::Prepared| {
            state().is_snapshot(&p.worktree, &p.base, &p.snapshot)
        };

        let first = snapshot();
        let target = state().target;
        assert!(holds(&first));
        // The deleted file is missing on both sides, and that is usual.
        assert!(!work.join("old.txt").exists() && !first.worktree.join("old.txt").exists());

        // Bytes changed after the snapshot, then back.
        std::fs::write(work.join("notes.txt"), "three\n").unwrap();
        assert_ne!(state().target, target);
        assert!(!holds(&first));
        std::fs::write(work.join("notes.txt"), "two\n").unwrap();
        assert_eq!(state().target, target);
        assert!(holds(&first));

        // The tree was something else at the snapshot and is back now: the
        // targets before and after are equal, and the snapshot is not it.
        std::fs::write(work.join("notes.txt"), "other\n").unwrap();
        let other = snapshot();
        std::fs::write(work.join("notes.txt"), "two\n").unwrap();
        assert_eq!(state().target, target);
        assert!(!holds(&other), "other bytes in the snapshot");

        std::fs::write(work.join("extra.txt"), "extra\n").unwrap();
        let more = snapshot();
        std::fs::remove_file(work.join("extra.txt")).unwrap();
        assert_eq!(state().target, target);
        assert!(!holds(&more), "a path only the snapshot has");

        std::fs::remove_file(work.join("new.txt")).unwrap();
        let fewer = snapshot();
        std::fs::write(work.join("new.txt"), "new\n").unwrap();
        assert_eq!(state().target, target);
        assert!(!holds(&fewer), "a path the snapshot lacks");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |m| {
                std::fs::set_permissions(work.join("new.txt"), std::fs::Permissions::from_mode(m))
                    .unwrap();
            };
            // An untracked file's mode is in no `git status` output.
            // A mode that changes between the state and the snapshot: the
            // snapshot is held against the modes the state was made from,
            // not against the tree read again.
            let plain = state();
            mode(0o755);
            assert_ne!(state().target, target);
            assert!(!holds(&first), "an executable bit the snapshot lacks");
            let executable = snapshot();
            assert!(
                !plain.is_snapshot(&executable.worktree, &executable.base, &executable.snapshot),
                "the state was read before the file became executable"
            );
            assert!(holds(&executable));
            mode(0o644);
            assert!(!holds(&executable));
            assert_eq!(state().target, target);
        }

        // HEAD moved under the same changes: the snapshot's base is the
        // old HEAD.
        test_git(
            &work,
            &["commit", "-q", "--allow-empty", "--only", "-m", "x"],
        );
        assert_ne!(state().target, target);
        assert!(!holds(&first));
        assert!(holds(&snapshot()));
    }

    /// Anything read in part or out of the ordinary names no target, so
    /// nothing is recorded for it and no request is skipped (#592).
    #[test]
    fn an_unusual_tree_names_no_target() {
        let dir = tempfile::tempdir().unwrap();
        let repo = |name: &str| {
            let work = dir.path().join(name);
            std::fs::create_dir_all(&work).unwrap();
            test_git(&work, &["init", "-q", "-b", "main"]);
            test_git(&work, &["config", "core.autocrlf", "false"]);
            work
        };
        let committed = |name: &str| {
            let work = repo(name);
            std::fs::write(work.join("notes.txt"), "one\n").unwrap();
            test_git(&work, &["add", "-A"]);
            test_git(&work, &["commit", "-q", "-m", "first"]);
            std::fs::write(work.join("notes.txt"), "two\n").unwrap();
            work
        };

        // The usual: a modified file.
        let work = committed("usual");
        assert!(working_tree_state(&work).is_some());

        // No commit yet: there is no base to hold a snapshot against.
        let unborn = repo("unborn");
        std::fs::write(unborn.join("notes.txt"), "one\n").unwrap();
        assert!(fingerprint_status(&unborn, b"?? notes.txt\0", None).is_some());
        assert!(working_tree_state(&unborn).is_none(), "no commit yet");

        // A merge conflict.
        let conflict = committed("conflict");
        test_git(&conflict, &["checkout", "-q", "-b", "side"]);
        test_git(&conflict, &["commit", "-q", "-am", "side"]);
        test_git(&conflict, &["checkout", "-q", "main"]);
        std::fs::write(conflict.join("notes.txt"), "main\n").unwrap();
        test_git(&conflict, &["commit", "-q", "-am", "main"]);
        let merged = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["merge", "-q", "side"])
            .current_dir(&conflict)
            .output()
            .unwrap();
        assert!(!merged.status.success());
        assert!(working_tree_state(&conflict).is_none(), "a conflict");

        // A changed path that is a directory with its own repository.
        let nested = committed("nested");
        std::fs::create_dir_all(nested.join("inner")).unwrap();
        test_git(&nested.join("inner"), &["init", "-q"]);
        std::fs::write(nested.join("inner/a.txt"), "a\n").unwrap();
        test_git(&nested.join("inner"), &["add", "-A"]);
        test_git(&nested.join("inner"), &["commit", "-q", "-m", "inner"]);
        assert!(working_tree_state(&nested).is_none(), "a nested repository");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let linked = committed("linked");
            std::os::unix::fs::symlink("notes.txt", linked.join("link")).unwrap();
            assert!(working_tree_state(&linked).is_none(), "a symbolic link");

            // A file that cannot be read: its bytes are in no hash, so an
            // edit to it would not change the target.
            let locked = committed("locked");
            let secret = locked.join("secret.txt");
            std::fs::write(&secret, "x\n").unwrap();
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::File::open(&secret).is_err() {
                assert!(working_tree_state(&locked).is_none(), "an unreadable file");
            }
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(working_tree_state(&locked).is_some());
        }

        // A file name that is not UTF-8, where the file system takes one:
        // converted, it names no file, and edits to it would go unseen.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt as _;

            let odd = committed("odd");
            let name = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
            std::fs::write(odd.join(name), "x\n").unwrap();
            assert!(working_tree_state(&odd).is_none(), "a non-UTF-8 name");
            std::fs::remove_file(odd.join(name)).unwrap();
            assert!(working_tree_state(&odd).is_some());
        }
        assert!(
            tree_state(
                work.clone(),
                b"?? caf\xe9.txt\0".to_vec(),
                StopChanges::default()
            )
            .is_none()
        );
    }

    /// With a conversion between the files and what git stages, the same
    /// bytes and status can stand for another diff, so such a tree names
    /// no target: a review recorded under `core.autocrlf` one way is not
    /// a review of the tree under the other (#592).
    #[test]
    fn a_tree_git_may_convert_names_no_target() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        test_git(&work, &["init", "-q", "-b", "main"]);
        test_git(&work, &["config", "core.autocrlf", "true"]);
        std::fs::write(work.join("notes.txt"), "one\r\n").unwrap();
        std::fs::write(work.join("image.png"), "png 1\n").unwrap();
        test_git(&work, &["add", "-A"]);
        test_git(&work, &["commit", "-q", "-m", "first"]);
        std::fs::write(work.join("notes.txt"), "one\r\ntwo\r\n").unwrap();
        let target = || working_tree_state(&work).map(|state| state.target);

        // The same files and the same status under either setting, and
        // another diff: with `true`, no target at all.
        assert_eq!(target(), None, "core.autocrlf = true");
        test_git(&work, &["config", "core.autocrlf", "input"]);
        assert_eq!(target(), None, "core.autocrlf = input");
        test_git(&work, &["config", "core.autocrlf", "false"]);
        let plain = target().expect("no conversion");
        test_git(&work, &["config", "core.autocrlf", "true"]);
        assert_eq!(target(), None, "core.autocrlf = true again");
        test_git(&work, &["config", "core.autocrlf", "false"]);
        assert_eq!(target(), Some(plain.clone()));

        // An attribute on a changed path that converts it.
        let attributes = work.join(".git/info/attributes");
        std::fs::create_dir_all(attributes.parent().unwrap()).unwrap();
        for line in [
            "*.txt text",
            "*.txt text=auto",
            "*.txt eol=crlf",
            "*.txt filter=lfs",
            "*.txt ident",
            "*.txt working-tree-encoding=UTF-16",
        ] {
            std::fs::write(&attributes, format!("{line}\n")).unwrap();
            assert_eq!(target(), None, "{line}");
        }
        // One on another path does not, and `-text` is no conversion.
        std::fs::write(&attributes, "*.md text\n*.txt -text\n").unwrap();
        assert_eq!(target(), Some(plain.clone()));
        // Of several changed paths, one is enough.
        std::fs::write(work.join("image.png"), "png 2\n").unwrap();
        assert!(target().is_some());
        std::fs::write(&attributes, "*.png filter=lfs\n").unwrap();
        assert_eq!(target(), None, "one path of two");
    }

    /// A link is hashed by its target and never followed, and nothing but
    /// a regular file is opened, so a FIFO cannot block the fingerprint.
    #[cfg(unix)]
    #[test]
    fn the_fingerprint_opens_only_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(made.success());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&pipe, &link).unwrap();
        let mut buffer = [0; FINGERPRINT_BUFFER_BYTES];
        let hash = |path: &Path, buffer: &mut [u8; FINGERPRINT_BUFFER_BYTES]| {
            let mut hasher = DefaultHasher::new();
            match open_path(path)? {
                Opened::Link(target) => target.hash(&mut hasher),
                Opened::File(file, len) => {
                    hash_file_contents(file, len, buffer, &mut [&mut hasher])?;
                }
            }
            io::Result::Ok(hasher.finish())
        };
        assert!(hash(&pipe, &mut buffer).is_err());
        let to_pipe = hash(&link, &mut buffer).unwrap();
        // A link's hash is its target, not what the target holds.
        let file = dir.path().join("file");
        std::fs::write(&file, "text").unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let to_file = hash(&link, &mut buffer).unwrap();
        assert_ne!(to_pipe, to_file);
        std::fs::write(&file, "other text").unwrap();
        assert_eq!(hash(&link, &mut buffer).unwrap(), to_file);
        assert_ne!(hash(&file, &mut buffer).unwrap(), to_file);
        assert_eq!(
            path_kinds(b"?? link\0?? pipe\0?? file\0?? gone\0", dir.path()),
            [3, 5, KIND_FILE, KIND_MISSING]
        );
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
