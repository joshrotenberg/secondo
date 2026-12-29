//! The state database: SQLite in WAL mode, shared by every secondo process
//! on the machine through short transactions.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::envelope::{Envelope, JobInfo, JobState};

/// A server that has not sent a heartbeat for this long is treated as gone.
pub const SERVER_STALE_MS: i64 = 90_000;

/// How often a server sends a heartbeat.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS servers (
    id TEXT PRIMARY KEY,
    pid INTEGER NOT NULL,
    started_at INTEGER NOT NULL,
    heartbeat_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS jobs (
    id TEXT PRIMARY KEY,
    server_id TEXT NOT NULL,
    state TEXT NOT NULL,
    pid INTEGER,
    created_at INTEGER NOT NULL,
    finished_at INTEGER,
    info TEXT NOT NULL,
    envelope TEXT
);
CREATE INDEX IF NOT EXISTS jobs_state ON jobs (state);
CREATE INDEX IF NOT EXISTS jobs_created ON jobs (created_at);
CREATE TABLE IF NOT EXISTS sessions (
    host TEXT NOT NULL,
    session_id TEXT NOT NULL,
    host_pid INTEGER,
    transcript_path TEXT,
    cwd TEXT,
    started_at INTEGER NOT NULL,
    seen_at INTEGER NOT NULL,
    ended_at INTEGER,
    PRIMARY KEY (host, session_id)
);
CREATE TABLE IF NOT EXISTS delegate_collections (
    job_id TEXT NOT NULL,
    generation INTEGER NOT NULL,
    nonce TEXT NOT NULL UNIQUE,
    server_id TEXT NOT NULL,
    worktree TEXT NOT NULL,
    git_dir TEXT NOT NULL,
    head TEXT NOT NULL,
    index_id TEXT NOT NULL,
    files TEXT NOT NULL,
    ref TEXT,
    commit_id TEXT,
    source TEXT,
    done INTEGER NOT NULL DEFAULT 0,
    at INTEGER NOT NULL,
    PRIMARY KEY (job_id, generation)
);
CREATE TABLE IF NOT EXISTS stop_gates (
    host TEXT NOT NULL,
    session_id TEXT NOT NULL,
    at INTEGER NOT NULL,
    tree TEXT NOT NULL DEFAULT '',
    note_pending INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (host, session_id)
);
CREATE TABLE IF NOT EXISTS dismissals (
    repo TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    file TEXT,
    line_start INTEGER,
    line_end INTEGER,
    title TEXT NOT NULL,
    reason TEXT NOT NULL,
    note TEXT,
    job_id TEXT NOT NULL,
    finding_id TEXT NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (repo, fingerprint)
);
";

/// A finding the agent dismissed, so later reviews of the same repository
/// do not raise it again.
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct Dismissal {
    /// The repository: its canonical git common directory, or the
    /// workspace outside git.
    pub repo: String,
    /// The finding's fingerprint when it was dismissed.
    pub fingerprint: String,
    /// The file it named, relative to the repository root.
    pub file: Option<String>,
    /// Its first line.
    pub line_start: Option<i64>,
    /// Its last line.
    pub line_end: Option<i64>,
    /// Its title.
    pub title: String,
    /// `known` or `not_relevant`.
    pub reason: String,
    /// Why, in the agent's words.
    pub note: Option<String>,
    /// The job that reported it.
    pub job_id: String,
    /// Its ID in that job's result.
    pub finding_id: String,
    /// When it was dismissed, in Unix milliseconds.
    pub at: i64,
}

/// Columns added after the first release, as (table, column, type).
const ADDED_COLUMNS: [(&str, &str, &str); 9] = [
    ("servers", "host_pid", "INTEGER"),
    ("jobs", "announced_at", "INTEGER"),
    ("jobs", "pid_started", "TEXT"),
    ("stop_gates", "tree", "TEXT NOT NULL DEFAULT ''"),
    ("servers", "host_started", "TEXT"),
    ("servers", "stopped_at", "INTEGER"),
    ("stop_gates", "note_pending", "INTEGER NOT NULL DEFAULT 0"),
    ("jobs", "branch_pruned", "INTEGER NOT NULL DEFAULT 0"),
    ("servers", "pid_started", "TEXT"),
];

/// How long the record of a server that shut down cleanly is kept, so its
/// host can still be told about its finished jobs.
pub const STOPPED_SERVER_KEEP_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// How long after a clean stop a host known only by its PID (no start time,
/// as on macOS) is still told about the stopped server's jobs. Longer, and a
/// new process that reused the PID could get them.
pub const STOPPED_SERVER_PID_ONLY_MS: i64 = 10 * 60 * 1000;

/// The host process a hook belongs to: its PID and, where the OS reports
/// it cheaply, its start time, so a later process that reused the PID does
/// not match a server of the earlier one.
#[derive(Debug, Clone, Copy)]
pub struct HostProcess<'a> {
    /// The host's PID.
    pub pid: u32,
    /// The host's start time, when known.
    pub started: Option<&'a str>,
}

/// A job taken from a server that went away: its backend PID and that
/// process's start time, to kill what it left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Orphan {
    /// The job.
    pub id: String,
    /// The backend process, if it was spawned.
    pub pid: Option<u32>,
    /// Its start time, as `host::start_time` reported it.
    pub pid_started: Option<String>,
}

/// A host session as the Session hook records it.
#[derive(Debug, Clone, Default)]
pub struct SessionRecord {
    /// `claude` or `codex`.
    pub host: String,
    /// The host's session ID.
    pub session_id: String,
    /// The host process.
    pub host_pid: Option<u32>,
    /// The host's transcript file.
    pub transcript_path: Option<String>,
    /// The session's working directory.
    pub cwd: Option<String>,
}

/// Errors from the state database, as messages.
pub type DbResult<T> = Result<T, String>;

fn err(e: rusqlite::Error) -> String {
    format!("state database: {e}")
}

/// A stored job.
#[derive(Debug, Clone)]
pub struct JobRecord {
    /// The job as created, with its current state.
    pub info: JobInfo,
    /// The server that owns it.
    pub server_id: String,
    /// The backend process ID, once spawned.
    pub pid: Option<u32>,
    /// The final envelope, once finished.
    pub envelope: Option<Envelope>,
}

/// The state database.
/// SQLITE_BUSY or SQLITE_LOCKED.
fn is_busy(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    /// Open or create the database at `path`.
    pub fn open(path: &Path) -> DbResult<Self> {
        let conn = Connection::open(path).map_err(err)?;
        conn.busy_timeout(Duration::from_secs(5)).map_err(err)?;
        // Switching a new database to WAL while another process does the
        // same can return SQLITE_BUSY without waiting on the busy timeout
        // (#368), so setup is retried for as long as that timeout.
        // Every wait, SQLite's and the pauses between tries, ends by one
        // deadline.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut pause = Duration::from_millis(5);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            conn.busy_timeout(left).map_err(err)?;
            match Self::setup(&conn) {
                Ok(()) => break,
                Err(e) if is_busy(&e) => {
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        return Err(err(e));
                    }
                    std::thread::sleep(pause.min(left));
                    pause = (pause * 2).min(Duration::from_millis(200));
                }
                Err(e) => return Err(err(e)),
            }
        }
        conn.busy_timeout(Duration::from_secs(5)).map_err(err)?;
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    /// WAL, the schema, and any columns added since a table was created.
    fn setup(conn: &Connection) -> rusqlite::Result<()> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(SCHEMA)?;
        for (table, column, ty) in ADDED_COLUMNS {
            let present: bool = conn.query_row(
                &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?1"),
                params![column],
                |row| row.get::<_, i64>(0),
            )? > 0;
            if !present {
                // Another process may add it first; a duplicate column is fine.
                match conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} {ty}"), []) {
                    Err(e) if is_busy(&e) => return Err(e),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn with<T>(&self, f: impl FnOnce(&mut Connection) -> DbResult<T>) -> DbResult<T> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| "state database: lock poisoned".to_string())?;
        f(&mut conn)
    }

    /// Record this server and its first heartbeat. `pid_started` is the
    /// server process's start time as `host::start_time` reports it, so a
    /// later process that reused the PID is not taken for this server.
    pub fn register_server(
        &self,
        id: &str,
        pid: u32,
        pid_started: Option<&str>,
        host_pid: Option<u32>,
        host_started: Option<&str>,
        now: i64,
    ) -> DbResult<()> {
        self.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO servers (id, pid, pid_started, host_pid, host_started, started_at, heartbeat_at)
                 VALUES (?1, ?2, ?6, ?3, ?5, ?4, ?4)",
                params![id, pid, host_pid, now, host_started, pid_started],
            )
            .map_err(err)?;
            Ok(())
        })
    }

    /// Update this server's heartbeat.
    pub fn heartbeat(&self, id: &str, now: i64) -> DbResult<()> {
        self.with(|c| {
            c.execute(
                "UPDATE servers SET heartbeat_at = ?2 WHERE id = ?1",
                params![id, now],
            )
            .map_err(err)?;
            Ok(())
        })
    }

    /// Mark this server stopped at shutdown. The record stays, so a later
    /// server of the same host still announces this server's finished jobs;
    /// records stopped longer than [`STOPPED_SERVER_KEEP_MS`] are removed.
    pub fn stop_server(&self, id: &str, now: i64) -> DbResult<()> {
        self.with(|c| {
            c.execute(
                "UPDATE servers SET stopped_at = ?2 WHERE id = ?1",
                params![id, now],
            )
            .map_err(err)?;
            c.execute(
                "DELETE FROM servers WHERE stopped_at IS NOT NULL AND stopped_at < ?1",
                params![now - STOPPED_SERVER_KEEP_MS],
            )
            .map_err(err)?;
            Ok(())
        })
    }

    /// Mark running jobs whose server went away as failed. A server is gone
    /// when it has no record, when it stopped, or when `alive` says its PID
    /// is gone. A server with a stale heartbeat is gone too, unless its PID
    /// still belongs to the same process: `start_time` of the PID equals
    /// the start time recorded at registration. A machine that slept, or a
    /// server that was stopped or starved, leaves a stale heartbeat on a
    /// server that still runs its jobs (#586). A record with no start time
    /// (written by an older secondo) is judged by the heartbeat alone, and
    /// so is every record where `start_time` returns `None`. `start_time`
    /// may be slow (it runs `ps` on macOS), so it is called before the write
    /// transaction, not inside it. A stale server that got its first running
    /// job between the two was not asked about: it is left for the next
    /// call. Returns the jobs marked.
    pub fn fail_orphans(
        &self,
        now: i64,
        envelope_for: impl Fn(&JobRecord) -> Envelope,
        alive: impl Fn(u32) -> bool,
        start_time: impl Fn(u32) -> Option<String>,
    ) -> DbResult<Vec<Orphan>> {
        // Servers with a stale heartbeat and a running job that are still
        // the process that registered.
        let stale: Vec<(String, u32, String)> = self.with(|c| {
            let mut stmt = c
                .prepare(
                    "SELECT id, pid, pid_started FROM servers
                     WHERE stopped_at IS NULL AND heartbeat_at < ?1 AND pid_started IS NOT NULL
                       AND id IN (SELECT server_id FROM jobs WHERE state = 'running')",
                )
                .map_err(err)?;
            let rows = stmt
                .query_map(params![now - SERVER_STALE_MS], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .map_err(err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(err)?;
            Ok(rows)
        })?;
        let asked: std::collections::HashSet<String> =
            stale.iter().map(|(id, _, _)| id.clone()).collect();
        let same_process: std::collections::HashSet<String> = stale
            .into_iter()
            .filter(|(_, pid, started)| {
                alive(*pid) && start_time(*pid).as_deref() == Some(started.as_str())
            })
            .map(|(id, _, _)| id)
            .collect();
        self.with(|c| {
            let tx = c
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(err)?;
            let orphans = {
                let mut stmt = tx
                    .prepare(
                        "SELECT j.id, j.server_id, j.pid, j.info, j.pid_started, s.pid,
                                s.heartbeat_at, s.stopped_at IS NOT NULL,
                                s.pid_started IS NOT NULL
                         FROM jobs j LEFT JOIN servers s ON s.id = j.server_id
                         WHERE j.state = 'running'",
                    )
                    .map_err(err)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<u32>>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, Option<i64>>(5)?,
                            row.get::<_, Option<i64>>(6)?,
                            row.get::<_, Option<bool>>(7)?,
                            row.get::<_, Option<bool>>(8)?,
                        ))
                    })
                    .map_err(err)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(err)?
            };
            let mut out = Vec::new();
            for (id, server_id, pid, info, pid_started, server_pid, heartbeat, stopped, recorded) in
                orphans
            {
                let gone = match server_pid.and_then(|p| u32::try_from(p).ok()) {
                    None => true,
                    Some(_) if stopped == Some(true) => true,
                    Some(p) if !alive(p) => true,
                    // A stale heartbeat, unless the server was found
                    // above to be the same process still. One that
                    // stopped since then was caught by the arm before.
                    // One with a recorded start time that was not asked
                    // about had no running job then: a live server whose
                    // heartbeat is still stale can start a job in between,
                    // so the next sweep decides.
                    Some(_) => {
                        heartbeat.is_some_and(|h| h < now - SERVER_STALE_MS)
                            && !same_process.contains(&server_id)
                            && (asked.contains(&server_id) || recorded != Some(true))
                    }
                };
                if !gone {
                    continue;
                }
                let Ok(info) = serde_json::from_str::<JobInfo>(&info) else {
                    continue;
                };
                let record = JobRecord {
                    info,
                    server_id,
                    pid,
                    envelope: None,
                };
                let envelope = envelope_for(&record);
                let state = envelope
                    .job
                    .as_ref()
                    .map(|j| j.state)
                    .unwrap_or(JobState::Failed);
                let info_json = envelope
                    .job
                    .as_ref()
                    .and_then(|j| serde_json::to_string(j).ok())
                    .unwrap_or_default();
                let env_json = serde_json::to_string(&envelope).unwrap_or_default();
                tx.execute(
                    "UPDATE jobs SET state = ?2, finished_at = ?3, info = ?4, envelope = ?5 WHERE id = ?1",
                    params![id, state.as_str(), now, info_json, env_json],
                )
                .map_err(err)?;
                out.push(Orphan {
                    id,
                    pid,
                    pid_started,
                });
            }
            tx.commit().map_err(err)?;
            Ok(out)
        })
    }

    /// Insert a new running job, unless `max_jobs` jobs owned by live
    /// servers are already running. Returns false when the limit is reached.
    pub fn insert_job_within_limit(
        &self,
        info: &JobInfo,
        server_id: &str,
        max_jobs: usize,
        now: i64,
    ) -> DbResult<bool> {
        self.insert_job_admitted(info, server_id, max_jobs, now, &|| true)
    }

    /// [`Db::insert_job_within_limit`], also refusing when `admit` returns
    /// false. `admit` is asked inside the write transaction, after a slot
    /// is found, so a caller that waited for the lock can still say no.
    pub fn insert_job_admitted(
        &self,
        info: &JobInfo,
        server_id: &str,
        max_jobs: usize,
        now: i64,
        admit: &dyn Fn() -> bool,
    ) -> DbResult<bool> {
        let info_json = serde_json::to_string(info).map_err(|e| e.to_string())?;
        self.with(|c| {
            let tx = c
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(err)?;
            let running: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM jobs j JOIN servers s ON s.id = j.server_id
                     WHERE j.state = 'running' AND s.heartbeat_at >= ?1 AND s.stopped_at IS NULL",
                    params![now - SERVER_STALE_MS],
                    |row| row.get(0),
                )
                .map_err(err)?;
            if running >= max_jobs as i64 || !admit() {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO jobs (id, server_id, state, created_at, info) VALUES (?1, ?2, 'running', ?3, ?4)",
                params![info.id, server_id, now, info_json],
            )
            .map_err(err)?;
            tx.commit().map_err(err)?;
            Ok(true)
        })
    }

    /// The running job, if any, whose backend process is one of `pids`:
    /// its ID, and whether the start time recorded for it matches
    /// `start_time` of that PID now. A job without a recorded start time
    /// matches on the PID alone.
    pub fn running_job_among(
        &self,
        pids: &[u32],
        start_time: impl Fn(u32) -> Option<String>,
    ) -> DbResult<Option<String>> {
        if pids.is_empty() {
            return Ok(None);
        }
        let rows: Vec<(String, u32, Option<String>)> = self.with(|c| {
            let mut stmt = c
                .prepare(
                    "SELECT id, pid, pid_started FROM jobs WHERE state = 'running' AND pid IS NOT NULL",
                )
                .map_err(err)?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(err)?;
            Ok(rows)
        })?;
        Ok(rows
            .into_iter()
            .find(|(_, pid, started)| {
                pids.contains(pid)
                    && started
                        .as_deref()
                        .is_none_or(|s| start_time(*pid).as_deref() == Some(s))
            })
            .map(|(id, _, _)| id))
    }

    /// Record the backend process ID.
    pub fn set_pid(&self, id: &str, pid: u32, started: Option<&str>) -> DbResult<()> {
        self.with(|c| {
            c.execute(
                "UPDATE jobs SET pid = ?2, pid_started = ?3 WHERE id = ?1",
                params![id, pid, started],
            )
            .map_err(err)?;
            Ok(())
        })
    }

    /// Forget the backend process ID once the process has been waited on:
    /// its PID is free for the OS to reuse, so a later check would find
    /// another process (#397).
    pub fn clear_pid(&self, id: &str) -> DbResult<()> {
        self.with(|c| {
            c.execute(
                "UPDATE jobs SET pid = NULL, pid_started = NULL WHERE id = ?1",
                params![id],
            )
            .map_err(err)?;
            Ok(())
        })
    }

    /// Record a finished job and its envelope.
    pub fn finish(&self, envelope: &Envelope, now: i64) -> DbResult<()> {
        let Some(job) = &envelope.job else {
            return Err("finish called without a job".to_string());
        };
        let info_json = serde_json::to_string(job).map_err(|e| e.to_string())?;
        let env_json = serde_json::to_string(envelope).map_err(|e| e.to_string())?;
        let generation = collection_generation(envelope);
        self.with(|c| {
            let tx = c
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(err)?;
            fence_collection(&tx, &job.id, generation)?;
            tx.execute(
                "UPDATE jobs SET state = ?2, finished_at = ?3, info = ?4, envelope = ?5 WHERE id = ?1",
                params![job.id, job.state.as_str(), now, info_json, env_json],
            )
            .map_err(err)?;
            tx.commit().map_err(err)
        })
    }

    /// Mark a job's result as seen by the agent, so the Inbox hook does not
    /// announce it.
    pub fn mark_announced(&self, id: &str, now: i64) -> DbResult<()> {
        self.with(|c| {
            c.execute(
                "UPDATE jobs SET announced_at = ?2 WHERE id = ?1 AND announced_at IS NULL",
                params![id, now],
            )
            .map_err(err)?;
            Ok(())
        })
    }

    /// Record a session start (or a later event of the same session).
    pub fn record_session(&self, s: &SessionRecord, now: i64) -> DbResult<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO sessions (host, session_id, host_pid, transcript_path, cwd, started_at, seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
                 ON CONFLICT (host, session_id) DO UPDATE SET
                   host_pid = COALESCE(excluded.host_pid, host_pid),
                   transcript_path = COALESCE(excluded.transcript_path, transcript_path),
                   cwd = COALESCE(excluded.cwd, cwd),
                   seen_at = excluded.seen_at,
                   ended_at = NULL",
                params![s.host, s.session_id, s.host_pid, s.transcript_path, s.cwd, now],
            )
            .map_err(err)?;
            Ok(())
        })
    }

    /// Record a session end.
    pub fn end_session(&self, host: &str, session_id: &str, now: i64) -> DbResult<()> {
        self.with(|c| {
            c.execute(
                "UPDATE sessions SET ended_at = ?3, seen_at = ?3 WHERE host = ?1 AND session_id = ?2",
                params![host, session_id, now],
            )
            .map_err(err)?;
            Ok(())
        })
    }

    /// Record the working tree a session started with, so the stop gate
    /// fires only on changes the session made. An existing row is kept.
    /// `tree` is `""` for a clean tree. The baseline (`at = 0`) is exempt
    /// from the gate's interval.
    pub fn record_stop_baseline(&self, host: &str, session_id: &str, tree: &str) -> DbResult<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO stop_gates (host, session_id, at, tree) VALUES (?1, ?2, 0, ?3)
                 ON CONFLICT (host, session_id) DO NOTHING",
                params![host, session_id, tree],
            )
            .map(|_| ())
            .map_err(err)
        })
    }

    /// Take the stop gate for a host session: true, and the time and tree
    /// recorded, when it has not fired within `interval_ms` and the working
    /// tree `tree` differs from the last gated one. One statement, so two
    /// hooks cannot both take it. Taking it clears a pending note: note
    /// mode sets it again, and other modes have dealt with these changes.
    pub fn take_stop_gate(
        &self,
        host: &str,
        session_id: &str,
        now: i64,
        interval_ms: i64,
        tree: &str,
    ) -> DbResult<bool> {
        self.with(|c| {
            let changed = c
                .execute(
                    "INSERT INTO stop_gates (host, session_id, at, tree) VALUES (?1, ?2, ?3, ?5)
                     ON CONFLICT (host, session_id) DO UPDATE
                     SET at = excluded.at, tree = excluded.tree, note_pending = 0
                     WHERE (stop_gates.at = 0 OR stop_gates.at <= ?3 - ?4)
                       AND stop_gates.tree <> excluded.tree",
                    params![host, session_id, now, interval_ms, tree],
                )
                .map_err(err)?;
            Ok(changed == 1)
        })
    }

    /// The working tree recorded for a host session's stop gate: its
    /// baseline, or the tree last gated.
    pub fn stop_tree(&self, host: &str, session_id: &str) -> DbResult<Option<String>> {
        self.with(|c| {
            c.query_row(
                "SELECT tree FROM stop_gates WHERE host = ?1 AND session_id = ?2",
                params![host, session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(err)
        })
    }

    /// Replace the working tree recorded for a host session's stop gate,
    /// if it is still `old`: the same tree, described again. Nothing else
    /// about the gate changes.
    pub fn replace_stop_tree(
        &self,
        host: &str,
        session_id: &str,
        old: &str,
        new: &str,
    ) -> DbResult<()> {
        self.with(|c| {
            c.execute(
                "UPDATE stop_gates SET tree = ?4
                 WHERE host = ?1 AND session_id = ?2 AND tree = ?3",
                params![host, session_id, old, new],
            )
            .map(|_| ())
            .map_err(err)
        })
    }

    /// Leave a review suggestion for the session's next prompt (note mode).
    pub fn set_stop_note(&self, host: &str, session_id: &str) -> DbResult<()> {
        self.with(|c| {
            c.execute(
                "UPDATE stop_gates SET note_pending = 1 WHERE host = ?1 AND session_id = ?2",
                params![host, session_id],
            )
            .map(|_| ())
            .map_err(err)
        })
    }

    /// The tree recorded with the session's pending review suggestion, if
    /// one is pending.
    pub fn stop_note_tree(&self, host: &str, session_id: &str) -> DbResult<Option<String>> {
        self.with(|c| {
            c.query_row(
                "SELECT tree FROM stop_gates
                 WHERE host = ?1 AND session_id = ?2 AND note_pending = 1",
                params![host, session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(err)
        })
    }

    /// Take the session's pending review suggestion: true once per note,
    /// and only while the working tree still has uncommitted changes
    /// (`dirty`). A note for changes that were committed or discarded is
    /// dropped.
    pub fn take_stop_note(&self, host: &str, session_id: &str, dirty: bool) -> DbResult<bool> {
        self.with(|c| {
            let changed = c
                .execute(
                    "UPDATE stop_gates SET note_pending = 0
                     WHERE host = ?1 AND session_id = ?2 AND note_pending = 1",
                    params![host, session_id],
                )
                .map_err(err)?;
            Ok(changed == 1 && dirty)
        })
    }

    /// Record a dismissal, replacing one with the same fingerprint.
    pub fn add_dismissal(&self, d: &Dismissal) -> DbResult<()> {
        self.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO dismissals
                 (repo, fingerprint, file, line_start, line_end, title, reason, note, job_id,
                  finding_id, at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    d.repo,
                    d.fingerprint,
                    d.file,
                    d.line_start,
                    d.line_end,
                    d.title,
                    d.reason,
                    d.note,
                    d.job_id,
                    d.finding_id,
                    d.at
                ],
            )
            .map(|_| ())
            .map_err(err)
        })
    }

    /// Remove a dismissal; true if there was one.
    pub fn remove_dismissal(&self, repo: &str, fingerprint: &str) -> DbResult<bool> {
        self.with(|c| {
            c.execute(
                "DELETE FROM dismissals WHERE repo = ?1 AND fingerprint = ?2",
                params![repo, fingerprint],
            )
            .map(|n| n == 1)
            .map_err(err)
        })
    }

    /// A repository's dismissals, oldest first.
    pub fn dismissals(&self, repo: &str) -> DbResult<Vec<Dismissal>> {
        self.with(|c| {
            let mut stmt = c
                .prepare(
                    "SELECT repo, fingerprint, file, line_start, line_end, title, reason, note,
                            job_id, finding_id, at
                     FROM dismissals WHERE repo = ?1 ORDER BY at, fingerprint",
                )
                .map_err(err)?;
            let rows = stmt
                .query_map(params![repo], |r| {
                    Ok(Dismissal {
                        repo: r.get(0)?,
                        fingerprint: r.get(1)?,
                        file: r.get(2)?,
                        line_start: r.get(3)?,
                        line_end: r.get(4)?,
                        title: r.get(5)?,
                        reason: r.get(6)?,
                        note: r.get(7)?,
                        job_id: r.get(8)?,
                        finding_id: r.get(9)?,
                        at: r.get(10)?,
                    })
                })
                .map_err(err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(err)
        })
    }

    /// One session, for tests and `secondo doctor`.
    pub fn session(
        &self,
        host: &str,
        session_id: &str,
    ) -> DbResult<Option<(SessionRecord, Option<i64>)>> {
        self.with(|c| {
            c.query_row(
                "SELECT host_pid, transcript_path, cwd, ended_at FROM sessions WHERE host = ?1 AND session_id = ?2",
                params![host, session_id],
                |row| {
                    Ok((
                        SessionRecord {
                            host: host.to_string(),
                            session_id: session_id.to_string(),
                            host_pid: row.get(0)?,
                            transcript_path: row.get(1)?,
                            cwd: row.get(2)?,
                        },
                        row.get(3)?,
                    ))
                },
            )
            .optional()
            .map_err(err)
        })
    }

    /// Finished jobs of servers started by `host_pid` that the agent has
    /// not seen: servers that are live, or that shut down cleanly (any time
    /// when the host's start time matches, otherwise for
    /// [`STOPPED_SERVER_PID_ONLY_MS`], since the PID alone may have been
    /// reused), oldest first. Up to `limit` are returned and marked
    /// announced in the same transaction; the count of the rest comes back
    /// too.
    pub fn take_announcements(
        &self,
        host: HostProcess<'_>,
        limit: usize,
        now: i64,
    ) -> DbResult<(Vec<JobRecord>, usize)> {
        self.with(|c| {
            let tx = c
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(err)?;
            let mut out = Vec::new();
            let mut ids = Vec::new();
            let mut rest = 0usize;
            {
                let mut stmt = tx
                    .prepare(
                        "SELECT j.info, j.server_id, j.pid, j.envelope, j.id FROM jobs j
                         JOIN servers s ON s.id = j.server_id
                         WHERE s.host_pid = ?1
                           AND (?3 IS NULL OR s.host_started IS NULL OR s.host_started = ?3)
                           AND (CASE WHEN s.stopped_at IS NULL THEN s.heartbeat_at >= ?2
                                     ELSE (?3 IS NOT NULL AND s.host_started = ?3) OR s.stopped_at >= ?4
                                END)
                           AND j.state != 'running' AND j.announced_at IS NULL
                         ORDER BY j.finished_at, j.created_at",
                    )
                    .map_err(err)?;
                let mut rows = stmt
                    .query(params![
                        host.pid,
                        now - SERVER_STALE_MS,
                        host.started,
                        now - STOPPED_SERVER_PID_ONLY_MS
                    ])
                    .map_err(err)?;
                while let Some(row) = rows.next().map_err(err)? {
                    let id: String = row.get(4).map_err(err)?;
                    if out.len() < limit {
                        if let Some(record) = row_to_record(row).map_err(err)? {
                            out.push(record);
                        }
                        ids.push(id);
                    } else {
                        rest += 1;
                    }
                }
            }
            for id in &ids {
                tx.execute(
                    "UPDATE jobs SET announced_at = ?2 WHERE id = ?1",
                    params![id, now],
                )
                .map_err(err)?;
            }
            tx.commit().map_err(err)?;
            Ok((out, rest))
        })
    }

    /// Running jobs of live servers started by `host_pid`, oldest first.
    pub fn running_for_host(&self, host: HostProcess<'_>, now: i64) -> DbResult<Vec<JobRecord>> {
        self.with(|c| {
            let mut stmt = c
                .prepare(
                    "SELECT j.info, j.server_id, j.pid, j.envelope FROM jobs j
                     JOIN servers s ON s.id = j.server_id
                     WHERE s.host_pid = ?1 AND s.heartbeat_at >= ?2 AND j.state = 'running'
                       AND s.stopped_at IS NULL
                       AND (?3 IS NULL OR s.host_started IS NULL OR s.host_started = ?3)
                     ORDER BY j.created_at",
                )
                .map_err(err)?;
            let rows = stmt
                .query_map(
                    params![host.pid, now - SERVER_STALE_MS, host.started],
                    row_to_record,
                )
                .map_err(err)?;
            let mut out = Vec::new();
            for row in rows {
                if let Some(record) = row.map_err(err)? {
                    out.push(record);
                }
            }
            Ok(out)
        })
    }

    /// One job.
    pub fn get(&self, id: &str) -> DbResult<Option<JobRecord>> {
        self.with(|c| {
            c.query_row(
                "SELECT info, server_id, pid, envelope FROM jobs WHERE id = ?1",
                params![id],
                row_to_record,
            )
            .optional()
            .map_err(err)
            .map(Option::flatten)
        })
    }

    /// Delegate jobs that finished before `before` and whose branch has not
    /// been looked at for pruning yet.
    pub fn delegates_to_prune(&self, before: i64) -> DbResult<Vec<JobRecord>> {
        self.with(|c| {
            let mut stmt = c
                .prepare(
                    "SELECT info, server_id, pid, envelope FROM jobs
                     WHERE finished_at IS NOT NULL AND finished_at < ?1 AND branch_pruned = 0
                       AND json_extract(info, '$.kind') = 'delegate'",
                )
                .map_err(err)?;
            let rows = stmt
                .query_map(params![before], row_to_record)
                .map_err(err)?;
            let mut out = Vec::new();
            for row in rows {
                if let Some(record) = row.map_err(err)? {
                    out.push(record);
                }
            }
            Ok(out)
        })
    }

    /// A finished delegate job that continued job `id` and holds a backend
    /// session, if any. A continuation that ended before its backend saved
    /// a session (cancelled at once, or the backend never started) did not
    /// take the work over, so `id` can still be continued.
    pub fn continued_by(&self, id: &str) -> DbResult<Option<String>> {
        self.with(|c| {
            c.query_row(
                "SELECT id FROM jobs WHERE json_extract(envelope, '$.result.continued_from') = ?1
                 AND (json_extract(envelope, '$.job.session') IS NOT NULL
                      OR json_extract(info, '$.session') IS NOT NULL)
                 ORDER BY created_at DESC LIMIT 1",
                params![id],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(err)
        })
    }

    /// When a job finished, in milliseconds since the epoch.
    pub fn finished_at(&self, id: &str) -> DbResult<Option<i64>> {
        self.with(|c| {
            c.query_row(
                "SELECT finished_at FROM jobs WHERE id = ?1",
                params![id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
            .map(Option::flatten)
            .map_err(err)
        })
    }

    /// Record that a job's branch was pruned, or did not need to be, and
    /// store `envelope` in place of its result when given.
    /// A job's backend PID and its recorded start time.
    pub fn pid_identity(&self, id: &str) -> DbResult<Option<(u32, Option<String>)>> {
        self.with(|c| {
            c.query_row(
                "SELECT pid, pid_started FROM jobs WHERE id = ?1 AND pid IS NOT NULL",
                params![id],
                |r| Ok((r.get::<_, u32>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()
            .map_err(err)
        })
    }

    /// Replace a finished job's stored envelope, keeping its state: work
    /// collected after the job ended. `finished_at` becomes `now`, so the
    /// branch it made gets the full branch TTL.
    pub fn replace_envelope(&self, id: &str, envelope: &Envelope, now: i64) -> DbResult<()> {
        let env_json = serde_json::to_string(envelope).map_err(|e| e.to_string())?;
        let generation = collection_generation(envelope);
        self.with(|c| {
            let tx = c
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(err)?;
            fence_collection(&tx, id, generation)?;
            tx.execute(
                "UPDATE jobs SET envelope = ?2, branch_pruned = 0, finished_at = ?3 WHERE id = ?1",
                params![id, env_json, now],
            )
            .map_err(err)?;
            tx.commit().map_err(err)
        })
    }

    /// Record a delegate collection before its ref is created: the
    /// worktree and what it held, and the ref and commits this attempt is
    /// about to publish. Returns the generation, one more than the job's
    /// last. A nonce is never recorded twice.
    pub fn begin_collection(&self, intent: &CollectionIntent, now: i64) -> DbResult<i64> {
        self.with(|c| {
            let tx = c
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(err)?;
            let generation: i64 = tx
                .query_row(
                    "SELECT COALESCE(MAX(generation), 0) + 1 FROM delegate_collections
                     WHERE job_id = ?1",
                    params![intent.job_id],
                    |row| row.get(0),
                )
                .map_err(err)?;
            tx.execute(
                "INSERT INTO delegate_collections
                 (job_id, generation, nonce, server_id, worktree, git_dir, head, index_id,
                  files, ref, commit_id, source, done, at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, ?13)",
                params![
                    intent.job_id,
                    generation,
                    intent.nonce,
                    intent.server_id,
                    intent.worktree,
                    intent.git_dir,
                    intent.head,
                    intent.index_id,
                    intent.files,
                    intent.reference,
                    intent.commit,
                    intent.source,
                    now
                ],
            )
            .map_err(err)?;
            tx.commit().map_err(err)?;
            Ok(generation)
        })
    }

    /// A job's delegate collections, oldest first.
    pub fn collections(&self, job_id: &str) -> DbResult<Vec<CollectionRecord>> {
        self.with(|c| {
            let mut stmt = c
                .prepare(
                    "SELECT job_id, nonce, server_id, worktree, git_dir, head, index_id, files,
                            ref, commit_id, source, generation, done
                     FROM delegate_collections WHERE job_id = ?1 ORDER BY generation",
                )
                .map_err(err)?;
            let rows = stmt
                .query_map(params![job_id], |row| {
                    Ok(CollectionRecord {
                        intent: CollectionIntent {
                            job_id: row.get(0)?,
                            nonce: row.get(1)?,
                            server_id: row.get(2)?,
                            worktree: row.get(3)?,
                            git_dir: row.get(4)?,
                            head: row.get(5)?,
                            index_id: row.get(6)?,
                            files: row.get(7)?,
                            reference: row.get(8)?,
                            commit: row.get(9)?,
                            source: row.get(10)?,
                        },
                        generation: row.get(11)?,
                        done: row.get::<_, i64>(12)? != 0,
                    })
                })
                .map_err(err)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(err)
        })
    }

    /// A job's last delegate collection.
    pub fn latest_collection(&self, job_id: &str) -> DbResult<Option<CollectionRecord>> {
        Ok(self.collections(job_id)?.pop())
    }
}

/// What a delegate collection is about to publish, recorded first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionIntent {
    /// The job.
    pub job_id: String,
    /// Chosen by this attempt, and part of its ref's name.
    pub nonce: String,
    /// The server that made the attempt.
    pub server_id: String,
    /// The worktree collected.
    pub worktree: String,
    /// Its git directory.
    pub git_dir: String,
    /// The worktree's `HEAD` commit when it was captured.
    pub head: String,
    /// What its index held then.
    pub index_id: String,
    /// The tree of its files then.
    pub files: String,
    /// The ref to create, if the run changed anything.
    pub reference: Option<String>,
    /// The result commit the ref is to point at.
    pub commit: Option<String>,
    /// The commit that holds what the result leaves out.
    pub source: Option<String>,
}

/// A recorded delegate collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionRecord {
    /// What was recorded before the ref was created.
    pub intent: CollectionIntent,
    /// Its number among the job's collections, from 1.
    pub generation: i64,
    /// Whether its verified result was stored.
    pub done: bool,
}

/// The generation of the delegate collection an envelope's result names.
fn collection_generation(envelope: &Envelope) -> Option<i64> {
    envelope.result.as_ref()?["collection"]["generation"].as_i64()
}

/// Refuse to store a result made by a collection that is no longer the
/// job's last: another server has collected since, and a stale one must
/// not publish over it. The collection is marked done in the transaction
/// that stores its result.
fn fence_collection(
    tx: &rusqlite::Transaction<'_>,
    job_id: &str,
    generation: Option<i64>,
) -> DbResult<()> {
    let latest: Option<i64> = tx
        .query_row(
            "SELECT MAX(generation) FROM delegate_collections WHERE job_id = ?1",
            params![job_id],
            |row| row.get(0),
        )
        .map_err(err)?;
    match (generation, latest) {
        (Some(generation), Some(latest)) if generation == latest => tx
            .execute(
                "UPDATE delegate_collections SET done = 1 WHERE job_id = ?1 AND generation = ?2",
                params![job_id, generation],
            )
            .map(|_| ())
            .map_err(err),
        (Some(generation), _) => Err(format!(
            "collection {generation} of job {job_id} is not its last, so its result was not stored"
        )),
        // A result that names no collection: from before a collection was
        // made, or one that keeps the worktree. It never replaces a
        // collected result's claim on the worktree, since removal asks for
        // a stored result that names the last collection.
        (None, _) => Ok(()),
    }
}

impl Db {
    pub fn mark_branch_pruned(&self, id: &str, envelope: Option<&Envelope>) -> DbResult<()> {
        let envelope = envelope
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| err(rusqlite::Error::ToSqlConversionFailure(Box::new(e))))?;
        self.with(|c| {
            c.execute(
                "UPDATE jobs SET branch_pruned = 1, envelope = COALESCE(?2, envelope) WHERE id = ?1",
                params![id, envelope],
            )
            .map(|_| ())
            .map_err(err)
        })
    }

    /// The most recent jobs, newest first, optionally only running ones.
    pub fn list(&self, running_only: bool, limit: usize) -> DbResult<Vec<JobRecord>> {
        self.with(|c| {
            let sql = if running_only {
                "SELECT info, server_id, pid, envelope FROM jobs WHERE state = 'running' ORDER BY created_at DESC LIMIT ?1"
            } else {
                "SELECT info, server_id, pid, envelope FROM jobs ORDER BY created_at DESC LIMIT ?1"
            };
            let mut stmt = c.prepare(sql).map_err(err)?;
            let rows = stmt
                .query_map(params![limit as i64], row_to_record)
                .map_err(err)?;
            let mut out = Vec::new();
            for row in rows {
                if let Some(record) = row.map_err(err)? {
                    out.push(record);
                }
            }
            Ok(out)
        })
    }
}

/// Rows with JSON that no longer parses are skipped rather than failing the
/// whole read.
fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<JobRecord>> {
    let info: String = row.get(0)?;
    let server_id: String = row.get(1)?;
    let pid: Option<u32> = row.get(2)?;
    let envelope: Option<String> = row.get(3)?;
    let Ok(info) = serde_json::from_str::<JobInfo>(&info) else {
        return Ok(None);
    };
    let mut envelope = envelope.and_then(|e| serde_json::from_str::<Envelope>(&e).ok());
    if info.kind == "delegate"
        && let Some(envelope) = &mut envelope
    {
        pin_legacy_delegate_take(envelope);
    }
    if (info.kind == "review" || info.kind == "challenge")
        && let Some(envelope) = &mut envelope
    {
        flag_malformed_findings(envelope);
    }
    Ok(Some(JobRecord {
        info,
        server_id,
        pid,
        envelope,
    }))
}

/// The warning results stored before #562 carry when a structured reply had
/// no findings list.
const LEGACY_NO_FINDINGS: &str = "the structured result has no findings list";

fn is_verdict(v: Option<&serde_json::Value>) -> bool {
    matches!(
        v.and_then(serde_json::Value::as_str),
        Some("approve" | "needs_attention" | "block")
    )
}

/// A review or challenge result stored before #562 can claim a verdict
/// without a valid findings list (#563). Show it as a new malformed reply
/// is shown: the claim in `raw`, the keys secondo prepared kept, and
/// `output_unparseable`, so no verdict is presented as a valid review.
fn flag_malformed_findings(envelope: &mut Envelope) {
    let Some(serde_json::Value::Object(result)) = &envelope.result else {
        return;
    };
    let legacy_warning = envelope.warnings.iter().any(|w| w == LEGACY_NO_FINDINGS);
    // A failed or unparsed job keeps only what secondo prepared.
    if !result.contains_key("verdict") && !result.contains_key("findings") && !legacy_warning {
        return;
    }
    let valid = is_verdict(result.get("verdict"))
        && result
            .get("findings")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|f| f.iter().all(serde_json::Value::is_object))
        // Normalization turned an all-dismissed reply into an approval and
        // kept the backend's own verdict as a string, which must be valid
        // too. A field of that name on any other result is the backend's.
        && !(result.get("verdict").and_then(serde_json::Value::as_str) == Some("approve")
            && result
                .get("backend_verdict")
                .is_some_and(|v| v.is_string() && !is_verdict(Some(v))));
    if valid {
        return;
    }
    // Keys secondo writes itself: `paths` for a challenge of files, and the
    // target, snapshot and coverage of a prepared diff, which always come
    // with a snapshot. Anything else came from the backend.
    let prepared: &[&str] = if result.contains_key("snapshot") {
        &["target", "snapshot", "coverage", "paths"]
    } else {
        &["paths"]
    };
    let (kept, claimed): (serde_json::Map<_, _>, serde_json::Map<_, _>) = result
        .clone()
        .into_iter()
        .partition(|(k, _)| prepared.contains(&k.as_str()));
    // The reply first, then any output that was already kept raw.
    let claimed = serde_json::Value::Object(claimed).to_string();
    envelope.raw = Some(match envelope.raw.take() {
        Some(old) if !old.is_empty() => format!("{claimed}\n{old}"),
        _ => claimed,
    });
    envelope.result = (!kept.is_empty()).then_some(serde_json::Value::Object(kept));
    if !envelope.warnings.iter().any(|w| w == "output_unparseable") {
        envelope.warnings.push("output_unparseable".to_string());
    }
}

// Older envelopes used the branch name in take. Preserve the original diff
// flags and use the chain base when the take spans several jobs.
fn pin_legacy_delegate_take(envelope: &mut Envelope) {
    let Some(result) = &mut envelope.result else {
        return;
    };
    let (Some(branch), Some(base)) = (
        result["branch"].as_str(),
        result["chain_base"]
            .as_str()
            .or_else(|| result["base"].as_str()),
    ) else {
        return;
    };
    let old_cherry_pick = format!("git cherry-pick {base}..{branch}");
    let old_diff_end = format!(" {base} {branch}");
    let commit = result["commit"].as_str().filter(|commit| {
        matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit())
    });
    let new_range = commit.map(|commit| format!("{base}..{commit}"));
    let new_diff_end = commit.map(|commit| format!(" {base} {commit}"));
    let Some(steps) = result
        .get_mut("take")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    let mut branch_based = false;
    for step in steps {
        let Some(command) = step.as_str() else {
            continue;
        };
        if command == old_cherry_pick {
            if let Some(range) = &new_range {
                *step = format!("git cherry-pick {range}").into();
            } else {
                branch_based = true;
            }
        } else if let Some((diff, apply)) = command.split_once(" | ")
            && diff.starts_with("git diff ")
            && let Some(prefix) = diff.strip_suffix(&old_diff_end)
        {
            if let Some(end) = &new_diff_end {
                *step = format!("{prefix}{end} | {apply}").into();
            } else {
                branch_based = true;
            }
        }
    }
    if branch_based {
        envelope.warnings.push(
            "This older result's take commands follow the current branch tip. Use the saved diff for the recorded patch."
                .to_string(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::Resolved;

    /// Servers that start together on a new state directory all open it
    /// (#368). Separate processes: within one, SQLite shares its locks.
    #[test]
    fn opening_a_new_database_from_many_processes_at_once_succeeds() {
        if let Some(path) = std::env::var_os("SECONDO_TEST_OPEN_DB") {
            // A child: wait for the release, open, and report through the
            // exit status.
            let go = Path::new(&path).with_extension("go");
            while !go.exists() {
                std::thread::sleep(Duration::from_millis(1));
            }
            if let Err(e) = Db::open(Path::new(&path)) {
                eprintln!("{e}");
                std::process::exit(3);
            }
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let mut failed = Vec::new();
        for _ in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state.db");
            let children: Vec<_> = (0..6)
                .map(|_| {
                    std::process::Command::new(&exe)
                        .args([
                            "--exact",
                            "db::tests::opening_a_new_database_from_many_processes_at_once_succeeds",
                            "--test-threads=1",
                            "--nocapture",
                        ])
                        .env("SECONDO_TEST_OPEN_DB", &path)
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::piped())
                        .spawn()
                        .unwrap()
                })
                .collect();
            // Released together once all are running.
            std::thread::sleep(Duration::from_millis(200));
            std::fs::write(path.with_extension("go"), "").unwrap();
            for child in children {
                let out = child.wait_with_output().unwrap();
                if !out.status.success() {
                    failed.push(String::from_utf8_lossy(&out.stderr).into_owned());
                }
            }
        }
        assert!(
            failed.is_empty(),
            "{} opens failed: {failed:?}",
            failed.len()
        );
    }

    fn job(id: &str) -> JobInfo {
        JobInfo {
            id: id.into(),
            kind: "ask".into(),
            state: JobState::Running,
            backend: "claude".into(),
            workspace: "/tmp".into(),
            resolved: Resolved {
                sandbox: "read_only".into(),
                ..Resolved::default()
            },
            session: None,
            host_session: None,
            created_at: "2026-12-18T00:00:00Z".into(),
            duration_ms: None,
        }
    }

    #[test]
    fn a_refused_admission_inserts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let now = 1_000_000;
        db.register_server("a", 1, None, None, None, now).unwrap();
        // A free slot, but the caller no longer wants it.
        assert!(
            !db.insert_job_admitted(&job("j-1"), "a", 2, now, &|| false)
                .unwrap()
        );
        assert!(
            db.insert_job_admitted(&job("j-1"), "a", 2, now, &|| true)
                .unwrap(),
            "j-1 was not inserted by the refused call"
        );
    }

    #[test]
    fn limit_counts_jobs_of_live_servers_only() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let now = 1_000_000;
        db.register_server("a", 1, None, None, None, now).unwrap();
        db.register_server("dead", 2, None, None, None, now - SERVER_STALE_MS - 1)
            .unwrap();
        assert!(
            db.insert_job_within_limit(&job("j-1"), "a", 2, now)
                .unwrap()
        );
        // A job owned by a stale server does not count.
        assert!(
            db.insert_job_within_limit(&job("j-x"), "dead", 9, now)
                .unwrap()
        );
        assert!(
            db.insert_job_within_limit(&job("j-2"), "a", 2, now)
                .unwrap()
        );
        assert!(
            !db.insert_job_within_limit(&job("j-3"), "a", 2, now)
                .unwrap()
        );
        assert!(db.get("j-3").unwrap().is_none());
    }

    /// The envelope a sweep gives an orphan in these tests.
    fn server_exited(r: &JobRecord) -> Envelope {
        let mut info = r.info.clone();
        info.state = JobState::Failed;
        Envelope {
            job: Some(info),
            ..Envelope::error(crate::envelope::ErrorInfo::new(
                crate::envelope::ErrorCode::BackendFailed,
                "server exited",
            ))
        }
    }

    /// #586: a stale heartbeat alone does not make a server gone. A server
    /// whose PID is alive with the start time recorded at registration is
    /// the same process (suspended or starved), and its job is left running.
    #[test]
    fn a_stale_server_that_is_the_same_live_process_keeps_its_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let now = 5_000_000;
        db.register_server(
            "asleep",
            7,
            Some("t-7"),
            None,
            None,
            now - SERVER_STALE_MS - 1,
        )
        .unwrap();
        db.insert_job_within_limit(&job("j-asleep"), "asleep", 9, now - SERVER_STALE_MS - 1)
            .unwrap();
        let marked = db
            .fail_orphans(
                now,
                server_exited,
                |_| true,
                |pid| (pid == 7).then(|| "t-7".to_string()),
            )
            .unwrap();
        assert_eq!(marked, []);
        assert_eq!(
            db.get("j-asleep").unwrap().unwrap().info.state,
            JobState::Running
        );
    }

    /// #586: a stale server whose PID is alive is still gone when the start
    /// time differs (the PID was reused), when the start time cannot be
    /// read now, or when none was recorded (a row from an older secondo).
    #[test]
    fn a_stale_server_whose_pid_was_reused_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let now = 5_000_000;
        let then = now - SERVER_STALE_MS - 1;
        db.register_server("reused", 7, Some("t-7"), None, None, then)
            .unwrap();
        db.register_server("unreadable", 8, Some("t-8"), None, None, then)
            .unwrap();
        db.register_server("older", 9, None, None, None, then)
            .unwrap();
        for (id, server) in [
            ("j-reused", "reused"),
            ("j-unreadable", "unreadable"),
            ("j-older", "older"),
        ] {
            db.insert_job_within_limit(&job(id), server, 9, then)
                .unwrap();
        }
        let marked = db
            .fail_orphans(
                now,
                server_exited,
                |_| true,
                |pid| match pid {
                    7 => Some("t-later".to_string()),
                    9 => Some("t-9".to_string()),
                    _ => None,
                },
            )
            .unwrap();
        let mut ids: Vec<&str> = marked.iter().map(|o| o.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["j-older", "j-reused", "j-unreadable"]);
        assert_eq!(db.list(true, 10).unwrap().len(), 0);
    }

    /// #586: the start times are read before the write transaction. A live
    /// server whose heartbeat is still stale can start its first job in
    /// between. That job is not failed on a server nobody asked about: the
    /// next sweep asks and decides.
    #[test]
    fn a_job_started_while_the_sweep_reads_start_times_is_left_for_the_next_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let now = 5_000_000;
        let then = now - SERVER_STALE_MS - 1;
        db.register_server("busy", 7, Some("t-7"), None, None, then)
            .unwrap();
        db.register_server("late", 8, Some("t-8"), None, None, then)
            .unwrap();
        db.insert_job_within_limit(&job("j-busy"), "busy", 9, then)
            .unwrap();
        let asked = std::sync::Mutex::new(Vec::new());
        let marked = db
            .fail_orphans(
                now,
                server_exited,
                |_| true,
                |pid| {
                    asked.lock().unwrap().push(pid);
                    // "late" starts a job after the stale servers were read.
                    if db.get("j-late").unwrap().is_none() {
                        db.insert_job_within_limit(&job("j-late"), "late", 9, now)
                            .unwrap();
                    }
                    Some(format!("t-{pid}"))
                },
            )
            .unwrap();
        assert_eq!(*asked.lock().unwrap(), [7], "only \"busy\" had a job");
        assert_eq!(marked, []);
        assert_eq!(
            db.get("j-late").unwrap().unwrap().info.state,
            JobState::Running
        );
        // The next sweep asks about "late". Its PID now belongs to another
        // process, so its job is failed.
        let marked = db
            .fail_orphans(
                now,
                server_exited,
                |_| true,
                |pid| (pid == 7).then(|| "t-7".to_string()),
            )
            .unwrap();
        let ids: Vec<&str> = marked.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, ["j-late"]);
    }

    /// The servers here are gone by rules that #586 kept: a stale heartbeat
    /// with no start time recorded, and a dead PID. Since #586 a stale
    /// heartbeat with a recorded start time is checked against the process
    /// (the two tests above), so "asleep" is added: before #586 this test
    /// would have expected its job to be failed.
    #[test]
    fn orphans_of_stale_servers_are_failed() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let now = 5_000_000;
        db.register_server("live", 1, None, None, None, now)
            .unwrap();
        db.register_server("gone", 2, None, None, None, now - SERVER_STALE_MS - 1)
            .unwrap();
        db.register_server(
            "asleep",
            5,
            Some("t-5"),
            None,
            None,
            now - SERVER_STALE_MS - 1,
        )
        .unwrap();
        db.insert_job_within_limit(&job("j-asleep"), "asleep", 9, now)
            .unwrap();
        // Fresh heartbeat, but its process is dead.
        db.register_server("killed", 3, None, None, None, now)
            .unwrap();
        db.insert_job_within_limit(&job("j-live"), "live", 9, now)
            .unwrap();
        db.insert_job_within_limit(&job("j-gone"), "gone", 9, now)
            .unwrap();
        db.insert_job_within_limit(&job("j-killed"), "killed", 9, now)
            .unwrap();
        db.set_pid("j-killed", 4242, Some("t0")).unwrap();
        let marked = db
            .fail_orphans(
                now,
                server_exited,
                |pid| pid != 3,
                |pid| (pid == 5).then(|| "t-5".to_string()),
            )
            .unwrap();
        let ids: Vec<&str> = marked.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, ["j-gone", "j-killed"]);
        assert_eq!(marked[1].pid, Some(4242));
        assert_eq!(marked[1].pid_started.as_deref(), Some("t0"));
        assert_eq!(
            db.get("j-gone").unwrap().unwrap().info.state,
            JobState::Failed
        );
        assert_eq!(
            db.get("j-live").unwrap().unwrap().info.state,
            JobState::Running
        );
        assert_eq!(
            db.get("j-asleep").unwrap().unwrap().info.state,
            JobState::Running
        );
        assert_eq!(db.list(true, 10).unwrap().len(), 2);
    }

    fn finished(id: &str) -> Envelope {
        let mut info = job(id);
        info.state = JobState::Completed;
        Envelope {
            ok: true,
            job: Some(info),
            result: None,
            raw: None,
            usage: None,
            warnings: vec![],
            error: None,
            next_step: None,
        }
    }

    /// #563: a stored review whose findings are not a list reads back with
    /// no verdict, its coverage kept and its claim in `raw`; a valid one
    /// reads back unchanged.
    #[test]
    fn a_stored_result_with_malformed_findings_reads_back_as_unparsed() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let now = 1_000_000;
        db.register_server("s", 1, None, None, None, now).unwrap();
        let coverage = serde_json::json!({"files_reviewed": ["notes.txt"]});
        for (id, findings, valid) in [
            ("j-1", serde_json::Value::Null, false),
            ("j-2", serde_json::json!([{"title": "x"}]), true),
        ] {
            let mut info = job(id);
            info.kind = "review".into();
            assert!(db.insert_job_within_limit(&info, "s", 2, now).unwrap());
            let mut env = finished(id);
            env.job.as_mut().unwrap().kind = "review".into();
            env.result = Some(serde_json::json!({
                "verdict": "approve", "summary": "s", "findings": findings,
                "snapshot": "abc", "coverage": coverage,
            }));
            env.warnings = vec!["the structured result has no findings list".into()];
            db.finish(&env, now).unwrap();
            let read = db.get(id).unwrap().unwrap().envelope.unwrap();
            let result = read.result.unwrap();
            assert_eq!(result["coverage"], coverage);
            if valid {
                assert_eq!(result["verdict"], "approve");
                assert!(read.raw.is_none());
                continue;
            }
            assert!(result.get("verdict").is_none(), "{result}");
            let raw: serde_json::Value = serde_json::from_str(&read.raw.unwrap()).unwrap();
            assert_eq!(raw["verdict"], "approve");
            assert!(raw["findings"].is_null());
            assert!(raw.get("coverage").is_none());
            assert!(read.warnings.iter().any(|w| w == "output_unparseable"));
        }

        // Other shapes stored before #562.
        let cases = [
            // An invalid backend verdict normalized to an approval.
            (
                "j-3",
                serde_json::json!({"verdict": "approve", "backend_verdict": "pending",
                    "findings": [], "snapshot": "abc", "coverage": coverage}),
                None,
                vec![],
                true,
            ),
            // No verdict or findings, with the old warning.
            (
                "j-4",
                serde_json::json!({"summary": "Review incomplete", "snapshot": "abc"}),
                None,
                vec![LEGACY_NO_FINDINGS.to_string()],
                true,
            ),
            // A text challenge: no snapshot, so `coverage` is the backend's.
            (
                "j-5",
                serde_json::json!({"verdict": "approve", "findings": null,
                    "coverage": coverage}),
                Some("stdout noise".to_string()),
                vec![],
                true,
            ),
            // A failed review with only what secondo prepared.
            (
                "j-6",
                serde_json::json!({"snapshot": "abc", "coverage": coverage}),
                None,
                vec![],
                false,
            ),
            // A backend's own `backend_verdict` field on a valid block.
            (
                "j-8",
                serde_json::json!({"verdict": "block", "backend_verdict": null,
                    "findings": [{"title": "x"}]}),
                None,
                vec![],
                false,
            ),
            // A valid dismissal of a block.
            (
                "j-7",
                serde_json::json!({"verdict": "approve", "backend_verdict": "block",
                    "findings": []}),
                None,
                vec![],
                false,
            ),
        ];
        for (id, result, raw, warnings, flagged) in cases {
            let mut info = job(id);
            info.kind = "challenge".into();
            assert!(db.insert_job_within_limit(&info, "s", 9, now).unwrap());
            let mut env = finished(id);
            env.job.as_mut().unwrap().kind = "challenge".into();
            env.result = Some(result.clone());
            env.raw = raw.clone();
            env.warnings = warnings;
            db.finish(&env, now).unwrap();
            let read = db.get(id).unwrap().unwrap().envelope.unwrap();
            let unparsed = read.warnings.iter().any(|w| w == "output_unparseable");
            assert_eq!(unparsed, flagged, "{id}: {read:?}");
            if !flagged {
                assert_eq!(read.result, Some(result), "{id}");
                continue;
            }
            let got = read.raw.unwrap();
            let (first, rest) = got.split_once('\n').unwrap_or((&got, ""));
            let reply: serde_json::Value = serde_json::from_str(first).unwrap();
            assert!(reply.get("snapshot").is_none(), "{id}: {reply}");
            assert_eq!(rest, raw.as_deref().unwrap_or(""), "{id}");
            if id == "j-5" {
                assert_eq!(reply["coverage"], coverage, "{id}");
                assert!(read.result.is_none(), "{id}");
            } else {
                assert!(read.result.unwrap().get("verdict").is_none(), "{id}");
            }
        }
    }

    #[test]
    fn a_continuation_without_a_session_does_not_take_the_job_over() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let continuation = |id: &str, session: bool, state: JobState| {
            let mut env = finished(id);
            let info = env.job.as_mut().unwrap();
            info.state = state;
            info.session = session.then(|| crate::envelope::SessionInfo {
                provider_id: format!("s-{id}"),
                resume: String::new(),
            });
            env.result = Some(serde_json::json!({"continued_from": "j-a"}));
            db.insert_job_within_limit(env.job.as_ref().unwrap(), "s", 99, 1)
                .unwrap();
            db.finish(&env, 2).unwrap();
        };
        // Cancelled before the backend saved a session.
        continuation("j-b", false, JobState::Cancelled);
        assert_eq!(db.continued_by("j-a").unwrap(), None);
        continuation("j-c", true, JobState::Completed);
        assert_eq!(db.continued_by("j-a").unwrap().as_deref(), Some("j-c"));
    }

    #[test]
    fn announcements_are_per_host_capped_and_taken_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let now = 1_000_000;
        db.register_server("mine", 1, None, Some(77), None, now)
            .unwrap();
        db.register_server("other", 2, None, Some(88), None, now)
            .unwrap();
        db.register_server("old", 3, None, Some(77), None, now - SERVER_STALE_MS - 1)
            .unwrap();
        for (id, server) in [
            ("j-1", "mine"),
            ("j-2", "mine"),
            ("j-3", "mine"),
            ("j-o", "other"),
            ("j-x", "old"),
        ] {
            assert!(
                db.insert_job_within_limit(&job(id), server, 99, now)
                    .unwrap()
            );
            db.finish(&finished(id), now).unwrap();
        }
        db.mark_announced("j-3", now).unwrap();
        let host = |pid| HostProcess { pid, started: None };
        let (jobs, rest) = db.take_announcements(host(77), 1, now).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(rest, 1, "j-2 waits; j-3 was seen; j-x's server is gone");
        let (jobs, rest) = db.take_announcements(host(77), 5, now).unwrap();
        assert_eq!((jobs.len(), rest), (1, 0));
        assert_eq!(db.take_announcements(host(77), 5, now).unwrap().0.len(), 0);
        assert_eq!(db.take_announcements(host(88), 5, now).unwrap().0.len(), 1);
    }

    #[test]
    fn a_reused_host_pid_does_not_match_the_earlier_host() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let now = 1_000_000;
        db.register_server("s", 1, None, Some(77), Some("t-early"), now)
            .unwrap();
        assert!(
            db.insert_job_within_limit(&job("j-1"), "s", 99, now)
                .unwrap()
        );
        db.finish(&finished("j-1"), now).unwrap();
        let later = HostProcess {
            pid: 77,
            started: Some("t-later"),
        };
        assert_eq!(db.take_announcements(later, 5, now).unwrap().0.len(), 0);
        let unknown = HostProcess {
            pid: 77,
            started: None,
        };
        assert_eq!(
            db.take_announcements(unknown, 5, now).unwrap().0.len(),
            1,
            "without a start time the PID alone decides"
        );
    }

    #[test]
    fn a_cleanly_stopped_server_still_announces_to_its_host() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let now = 1_000_000;
        db.register_server("known", 1, None, Some(77), Some("t-1"), now)
            .unwrap();
        db.register_server("bare", 2, None, Some(88), None, now)
            .unwrap();
        for (id, server) in [("j-k", "known"), ("j-b", "bare")] {
            assert!(
                db.insert_job_within_limit(&job(id), server, 99, now)
                    .unwrap()
            );
            db.finish(&finished(id), now).unwrap();
        }
        // Left running at the stop (shutdown normally cancels it first).
        assert!(
            db.insert_job_within_limit(&job("j-run"), "known", 99, now)
                .unwrap()
        );
        db.stop_server("known", now).unwrap();
        db.stop_server("bare", now).unwrap();

        // A stopped server's running job does not count toward the limit,
        // is not listed as running, and is failed as an orphan.
        db.register_server("live", 4, None, Some(77), Some("t-1"), now)
            .unwrap();
        assert!(
            db.insert_job_within_limit(&job("j-new"), "live", 1, now)
                .unwrap()
        );
        let ids: Vec<String> = db
            .running_for_host(
                HostProcess {
                    pid: 77,
                    started: Some("t-1"),
                },
                now,
            )
            .unwrap()
            .into_iter()
            .map(|r| r.info.id)
            .collect();
        assert_eq!(ids, ["j-new"]);
        let orphans = db
            .fail_orphans(now, |r| finished(&r.info.id), |_| true, |_| None)
            .unwrap();
        assert_eq!(
            orphans.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
            ["j-run"]
        );
        db.mark_announced("j-run", now).unwrap();
        db.mark_announced("j-new", now).unwrap();

        // Long after the stop, the matching host start time still finds it.
        let later = now + STOPPED_SERVER_PID_ONLY_MS + 1;
        let host = HostProcess {
            pid: 77,
            started: Some("t-1"),
        };
        let other = HostProcess {
            pid: 77,
            started: Some("t-2"),
        };
        assert_eq!(db.take_announcements(other, 5, later).unwrap().0.len(), 0);
        assert_eq!(db.take_announcements(host, 5, later).unwrap().0.len(), 1);

        // Without a start time, only for a while after the stop.
        let bare = HostProcess {
            pid: 88,
            started: None,
        };
        assert_eq!(db.take_announcements(bare, 5, later).unwrap().0.len(), 0);
        assert_eq!(
            db.take_announcements(bare, 5, now + SERVER_STALE_MS * 2)
                .unwrap()
                .0
                .len(),
            1
        );

        // Old stopped records are removed at the next stop.
        db.register_server("next", 3, None, Some(77), Some("t-1"), now)
            .unwrap();
        db.stop_server("next", now + STOPPED_SERVER_KEEP_MS + 1)
            .unwrap();
        let left: i64 = db
            .with(|c| {
                c.query_row("SELECT COUNT(*) FROM servers", [], |r| r.get(0))
                    .map_err(err)
            })
            .unwrap();
        assert_eq!(left, 2, "the live server and the one stopped last are kept");
    }

    #[test]
    fn an_older_database_gains_the_new_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE servers (id TEXT PRIMARY KEY, pid INTEGER NOT NULL, started_at INTEGER NOT NULL, heartbeat_at INTEGER NOT NULL);
                 CREATE TABLE jobs (id TEXT PRIMARY KEY, server_id TEXT NOT NULL, state TEXT NOT NULL, pid INTEGER, created_at INTEGER NOT NULL, finished_at INTEGER, info TEXT NOT NULL, envelope TEXT);",
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        db.register_server("s", 1, Some("t-1"), Some(5), None, 10)
            .unwrap();
        db.insert_job_within_limit(&job("j-1"), "s", 9, 10).unwrap();
        db.mark_announced("j-1", 10).unwrap();
        // Opening again leaves the columns alone.
        Db::open(&path).unwrap();
    }
}
