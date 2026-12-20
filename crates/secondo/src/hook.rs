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
    Event, Host, Kind, MAX_LINES, STOP_REVIEW_NOTE, STOP_REVIEW_REASON, finished_line, more_line,
    output, running_line, stop_block,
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
        Kind::Inbox => inbox_on || noting,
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
                announce(&db, pid, now, &mut lines);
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
                announce(&db, pid, now, &mut lines);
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
                return Some(stop_block(STOP_REVIEW_REASON));
            }
            return None;
        }
        Kind::Other => {}
    }
    output(&event.hook_event_name, &lines)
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

fn announce(db: &Db, host: HostProcess<'_>, now: i64, lines: &mut Vec<String>) {
    let Ok((jobs, rest)) = db.take_announcements(host, MAX_LINES, now) else {
        return;
    };
    for r in &jobs {
        lines.push(finished_line(&r.info, r.envelope.as_ref()));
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
