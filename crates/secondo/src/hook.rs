//! `secondo hook --host claude|codex`: one short process per host hook event.
//!
//! It reads the event, makes at most one short transaction in the state
//! database, prints at most 8 KiB and exits 0 whatever happens. It never
//! starts a model process and never writes the host's env file.

use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::time::Duration;

use secondo_core::db::{Db, SessionRecord};
use secondo_core::{default_state_dir, parent_pid};
use secondo_hooks::{
    Event, Host, Kind, MAX_LINES, STOP_REVIEW_REASON, finished_line, more_line, output,
    running_line, stop_block,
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
    if env_flag("SECONDO_DEPTH").is_some_and(|d| d != "0")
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
    // A broken config file leaves the hooks on; the paid tools report it.
    let config =
        crate::config::load(crate::config::user_path().as_deref(), Some(&cwd)).unwrap_or_default();
    let (session_on, inbox_on) = (config.session_hook(), config.inbox_hook());
    let wanted = match kind {
        Kind::SessionStart => session_on || inbox_on,
        Kind::SessionEnd => session_on,
        Kind::Inbox => inbox_on,
        // Codex's block-stop output is unverified, so the gate is Claude only.
        Kind::Stop => {
            config.stop_review()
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
            if let Some(pid) = host_pid {
                if session_on && event.reannounces() {
                    for r in db.running_for_host(pid, now).unwrap_or_default() {
                        lines.push(running_line(&r.info));
                    }
                }
                if inbox_on {
                    announce(&db, pid, now, &mut lines);
                }
            }
        }
        Kind::SessionEnd => {
            if let Some(id) = &event.session_id {
                let _ = db.end_session(host.as_str(), id, now);
            }
        }
        Kind::Inbox => {
            if let Some(pid) = host_pid {
                announce(&db, pid, now, &mut lines);
            }
        }
        Kind::Stop => {
            let session_id = event.session_id.as_deref()?;
            // A review this host already started will report on its own.
            let reviewing = host_pid.is_some_and(|pid| {
                db.running_for_host(pid, now)
                    .unwrap_or_default()
                    .iter()
                    .any(|r| r.info.kind == "review")
            });
            if reviewing || !has_changes(&cwd) {
                return None;
            }
            let interval_ms =
                i64::try_from(config.stop_review_interval_seconds().saturating_mul(1000))
                    .unwrap_or(i64::MAX);
            if db
                .take_stop_gate(host.as_str(), session_id, now, interval_ms)
                .ok()?
            {
                return Some(stop_block(STOP_REVIEW_REASON));
            }
            return None;
        }
        Kind::Other => {}
    }
    output(&event.hook_event_name, &lines)
}

/// Whether `cwd` is in a git repository with uncommitted changes,
/// untracked files included. Any failure counts as no changes.
fn has_changes(cwd: &std::path::Path) -> bool {
    std::process::Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success() && !o.stdout.is_empty())
}

fn announce(db: &Db, host_pid: u32, now: i64, lines: &mut Vec<String>) {
    let Ok((jobs, rest)) = db.take_announcements(host_pid, MAX_LINES, now) else {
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
