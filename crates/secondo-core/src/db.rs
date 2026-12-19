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
";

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
pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    /// Open or create the database at `path`.
    pub fn open(path: &Path) -> DbResult<Self> {
        let conn = Connection::open(path).map_err(err)?;
        conn.busy_timeout(Duration::from_secs(5)).map_err(err)?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(err)?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(err)?;
        conn.execute_batch(SCHEMA).map_err(err)?;
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    fn with<T>(&self, f: impl FnOnce(&mut Connection) -> DbResult<T>) -> DbResult<T> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| "state database: lock poisoned".to_string())?;
        f(&mut conn)
    }

    /// Record this server and its first heartbeat.
    pub fn register_server(&self, id: &str, pid: u32, now: i64) -> DbResult<()> {
        self.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO servers (id, pid, started_at, heartbeat_at) VALUES (?1, ?2, ?3, ?3)",
                params![id, pid, now],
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

    /// Remove this server's record at shutdown.
    pub fn unregister_server(&self, id: &str) -> DbResult<()> {
        self.with(|c| {
            c.execute("DELETE FROM servers WHERE id = ?1", params![id])
                .map_err(err)?;
            Ok(())
        })
    }

    /// Mark running jobs whose server stopped sending heartbeats as failed.
    /// Returns the IDs marked.
    pub fn fail_orphans(
        &self,
        now: i64,
        envelope_for: impl Fn(&JobRecord) -> Envelope,
    ) -> DbResult<Vec<String>> {
        self.with(|c| {
            let tx = c
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(err)?;
            let orphans = {
                let mut stmt = tx
                    .prepare(
                        "SELECT j.id, j.server_id, j.pid, j.info FROM jobs j
                         LEFT JOIN servers s ON s.id = j.server_id
                         WHERE j.state = 'running'
                           AND (s.id IS NULL OR s.heartbeat_at < ?1)",
                    )
                    .map_err(err)?;
                let rows = stmt
                    .query_map(params![now - SERVER_STALE_MS], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<u32>>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    })
                    .map_err(err)?;
                rows.collect::<Result<Vec<_>, _>>().map_err(err)?
            };
            let mut ids = Vec::new();
            for (id, server_id, pid, info) in orphans {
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
                ids.push(id);
            }
            tx.commit().map_err(err)?;
            Ok(ids)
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
        let info_json = serde_json::to_string(info).map_err(|e| e.to_string())?;
        self.with(|c| {
            let tx = c
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(err)?;
            let running: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM jobs j JOIN servers s ON s.id = j.server_id
                     WHERE j.state = 'running' AND s.heartbeat_at >= ?1",
                    params![now - SERVER_STALE_MS],
                    |row| row.get(0),
                )
                .map_err(err)?;
            if running >= max_jobs as i64 {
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

    /// Record the backend process ID.
    pub fn set_pid(&self, id: &str, pid: u32) -> DbResult<()> {
        self.with(|c| {
            c.execute("UPDATE jobs SET pid = ?2 WHERE id = ?1", params![id, pid])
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
        self.with(|c| {
            c.execute(
                "UPDATE jobs SET state = ?2, finished_at = ?3, info = ?4, envelope = ?5 WHERE id = ?1",
                params![job.id, job.state.as_str(), now, info_json, env_json],
            )
            .map_err(err)?;
            Ok(())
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
    let envelope = envelope.and_then(|e| serde_json::from_str::<Envelope>(&e).ok());
    Ok(Some(JobRecord {
        info,
        server_id,
        pid,
        envelope,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::envelope::Resolved;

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
            created_at: "2026-12-18T00:00:00Z".into(),
            duration_ms: None,
        }
    }

    #[test]
    fn limit_counts_jobs_of_live_servers_only() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let now = 1_000_000;
        db.register_server("a", 1, now).unwrap();
        db.register_server("dead", 2, now - SERVER_STALE_MS - 1)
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

    #[test]
    fn orphans_of_stale_servers_are_failed() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let now = 5_000_000;
        db.register_server("live", 1, now).unwrap();
        db.register_server("gone", 2, now - SERVER_STALE_MS - 1)
            .unwrap();
        db.insert_job_within_limit(&job("j-live"), "live", 9, now)
            .unwrap();
        db.insert_job_within_limit(&job("j-gone"), "gone", 9, now)
            .unwrap();
        let marked = db
            .fail_orphans(now, |r| {
                let mut info = r.info.clone();
                info.state = JobState::Failed;
                Envelope {
                    job: Some(info),
                    ..Envelope::error(crate::envelope::ErrorInfo::new(
                        crate::envelope::ErrorCode::BackendFailed,
                        "server exited",
                    ))
                }
            })
            .unwrap();
        assert_eq!(marked, vec!["j-gone".to_string()]);
        assert_eq!(
            db.get("j-gone").unwrap().unwrap().info.state,
            JobState::Failed
        );
        assert_eq!(
            db.get("j-live").unwrap().unwrap().info.state,
            JobState::Running
        );
        assert_eq!(db.list(true, 10).unwrap().len(), 1);
    }
}
