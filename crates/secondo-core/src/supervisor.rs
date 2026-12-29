//! The job supervisor: one backend process per job, with a hard timeout, an
//! inactivity watchdog, cancel, and a limit on running jobs shared by every
//! secondo server on the machine.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, watch};

use crate::db::{self, Db, JobRecord};
use crate::envelope::{
    Envelope, ErrorCode, ErrorInfo, JobInfo, JobState, NextStep, Resolved, SessionInfo, Usage,
};
use crate::process::{ProcessSpec, Tree};

/// How much of stderr is kept for an error message.
const STDERR_TAIL_BYTES: usize = 4096;
/// How long a stopped process gets between SIGTERM and SIGKILL. A backend
/// stops the commands it runs in their own process groups when it gets
/// SIGTERM, which can take seconds on a loaded machine (#430). As long as
/// the guard in process.rs waits.
const KILL_GRACE: Duration = Duration::from_secs(5);
/// How long to wait for the process to exit after it closes stdout.
const EXIT_GRACE: Duration = Duration::from_secs(10);
/// How long stdout is read after the backend has exited and what it had
/// written by then has been read. Handling that output does not count,
/// however long writing the log and parsing take; the wait is for a
/// process it left holding the pipe open, which is killed with the
/// backend's group but may be in a group of its own (#590).
const DRAIN_GRACE: Duration = Duration::from_secs(2);
/// The most stdout read after the backend has exited. What the backend
/// itself left unread fits in the pipe, which holds far less; the rest
/// would come from a process that kept writing to it.
const DRAIN_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Turns a backend's output into a result. One per job.
pub trait OutputParser: Send + 'static {
    /// Called for each line of stdout. Returns a short progress message to
    /// show the caller, if the line is worth one.
    fn line(&mut self, line: &str) -> Option<String>;

    /// The backend session, once the output has named it.
    fn session(&self) -> Option<SessionInfo>;

    /// Whether the output has reached the event that ends a run, so the
    /// result is whole. A backend stopped for a timeout after that point
    /// has still produced its result (#590).
    fn complete(&self) -> bool {
        false
    }

    /// Called once, after the process has exited or been stopped.
    fn finish(self: Box<Self>, exit: &Exit) -> Parsed;
}

/// How the process ended.
#[derive(Debug, Clone)]
pub struct Exit {
    /// The exit code, when the process exited by itself.
    pub code: Option<i32>,
    /// The last 4 KiB of stderr.
    pub stderr_tail: String,
    /// Set when secondo stopped the process.
    pub stopped: Option<StopReason>,
}

/// Why secondo stopped a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// `timeout_seconds` passed.
    Timeout,
    /// No output for the inactivity limit.
    Idle,
    /// Cancelled by a caller or by server shutdown.
    Cancelled,
}

/// What a parser made of the output.
#[derive(Debug, Clone, Default)]
pub struct Parsed {
    /// The verb's result.
    pub result: Option<Value>,
    /// Output that could not be parsed.
    pub raw: Option<String>,
    /// Token counts.
    pub usage: Option<Usage>,
    /// The backend session.
    pub session: Option<SessionInfo>,
    /// The model the backend reported.
    pub model: Option<String>,
    /// Warnings for the envelope.
    pub warnings: Vec<String>,
    /// Set when the backend reported a failure.
    pub error: Option<ErrorInfo>,
}

/// Runs once when a job ends, or when it fails to start.
pub type OnFinish = Box<dyn FnOnce() + Send + 'static>;

/// Work on a finished job's envelope before it is stored, such as
/// delegate's commit and diff. Runs before [`OnFinish`].
pub type AfterRun = Box<dyn FnOnce(&mut Envelope) + Send + 'static>;

/// How late after its deadline the last slot try may still take a slot.
const ADMIT_GRACE: Duration = Duration::from_millis(50);

/// How often a call waiting for a job slot checks for one.
const SLOT_POLL: Duration = Duration::from_millis(500);

/// Why [`Supervisor`] did not start a job.
enum Refused {
    /// `max_jobs` jobs are running; the request, handed back.
    Full(Box<JobRequest>, Option<OnFinish>),
    Error(ErrorInfo),
}

/// A job to start.
pub struct JobRequest {
    /// The job ID, from [`Supervisor::new_job_id`] when the caller needs the
    /// job directory before the job starts. `None` picks one.
    pub id: Option<String>,
    /// The verb.
    pub kind: String,
    /// The backend name.
    pub backend: String,
    /// The workspace, absolute.
    pub workspace: PathBuf,
    /// What is used, as far as known before the run.
    pub resolved: Resolved,
    /// The process.
    pub spec: ProcessSpec,
    /// Hard limit on the whole job.
    pub timeout: Duration,
    /// The parser for its output.
    pub parser: Box<dyn OutputParser>,
    /// Cleanup after the job, such as removing its worktree.
    pub on_finish: Option<OnFinish>,
    /// The host session that asked for the job, when the host says.
    pub host_session: Option<String>,
    /// Work on the envelope before it is stored.
    pub after_run: Option<AfterRun>,
}

/// Supervisor settings.
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// The state directory.
    pub state_dir: PathBuf,
    /// Running jobs allowed across every server.
    pub max_jobs: usize,
    /// Inactivity limit: a job with no output for this long is stopped.
    pub idle_timeout: Duration,
}

impl SupervisorConfig {
    /// Defaults: `max_jobs` 4, `idle_timeout` 600 seconds: a Codex review
    /// can reason for over five minutes without printing (#356).
    pub fn new(state_dir: PathBuf) -> Self {
        SupervisorConfig {
            state_dir,
            max_jobs: 4,
            idle_timeout: Duration::from_secs(600),
        }
    }
}

struct Handle {
    cancel: Arc<Notify>,
    done: watch::Receiver<Option<Envelope>>,
    progress: watch::Receiver<Option<String>>,
    session: Arc<Mutex<Option<SessionInfo>>>,
}

/// Owns this server's jobs.
/// How old a worktree directory with no job record must be before cleanup
/// removes it: longer than a call can wait for a job slot (600 s) after
/// preparing it.
const UNRECORDED_WORKTREE_GRACE: Duration = Duration::from_secs(30 * 60);

/// How long a claim whose job has no record yet holds its worktree. A
/// continuation waiting for a job slot refreshes it.
const UNRECORDED_CLAIM_GRACE: Duration = Duration::from_secs(600);

/// How long after a job finished cleanup waits before removing a worktree
/// it left.
pub const FINISHED_WORKTREE_GRACE: Duration = Duration::from_secs(60 * 60);

/// The claim file next to a worktree directory.
fn claim_file(worktree: &Path) -> PathBuf {
    let mut name = worktree.file_name().unwrap_or_default().to_os_string();
    name.push(".claim");
    worktree.with_file_name(name)
}

/// The lock that serializes taking over a worktree's claim. An OS file
/// lock, so a claimant that dies releases it. The file is never removed:
/// unlinking it while another process holds or waits on it would split
/// the lock. One empty file per worktree name is left in `claim-locks/`.
fn open_claim_lock(worktree: &Path) -> Result<std::fs::File, String> {
    let file = claim_lock_file(worktree);
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(file)
        .map_err(|e| e.to_string())
}

/// The claim lock on a worktree, from [`Supervisor::claim_worktree_held`],
/// held until dropped.
pub struct ClaimLock(#[allow(dead_code)] std::fs::File);

/// Hold the claim lock for `worktree` until the returned file is dropped.
fn lock_claim(worktree: &Path) -> Result<std::fs::File, String> {
    let lock = open_claim_lock(worktree)?;
    lock.lock().map_err(|e| e.to_string())?;
    Ok(lock)
}

/// [`try_lock_claim`], retried for up to 200 ms: a child process forked
/// while the lock was held keeps it until it execs.
fn try_lock_claim_briefly(worktree: &Path) -> Result<std::fs::File, String> {
    let mut lock = try_lock_claim(worktree);
    for _ in 0..20 {
        if !lock.as_ref().is_err_and(|e| e == "in use") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        lock = try_lock_claim(worktree);
    }
    lock
}

/// Take the claim lock for `worktree` without waiting, held until the
/// returned file is dropped: "in use" when it is held elsewhere.
fn try_lock_claim(worktree: &Path) -> Result<std::fs::File, String> {
    let lock = open_claim_lock(worktree)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => Err("in use".to_string()),
        Err(std::fs::TryLockError::Error(e)) => Err(e.to_string()),
    }
}

/// In `claim-locks/` beside the worktrees directory, so nothing that
/// lists worktrees sees it.
fn claim_lock_file(worktree: &Path) -> PathBuf {
    let dir = worktree
        .parent()
        .and_then(Path::parent)
        .unwrap_or(Path::new("."))
        .join("claim-locks");
    let _ = std::fs::create_dir_all(&dir);
    let mut name = worktree.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    dir.join(name)
}

/// Collects a leftover worktree before cleanup removes it, given the job
/// that last worked there, its job directory and the worktree.
pub type OrphanCollector<'a> = dyn Fn(&JobRecord, &Path, &Path) -> Collected + 'a;

/// What an [`OrphanCollector`] did.
#[derive(Debug)]
pub enum Collected {
    /// Nothing to collect: remove the worktree.
    Nothing,
    /// Collected: store this envelope for the job, then remove the worktree.
    Stored(Envelope),
    /// Collecting failed: store this envelope (which says so) and keep the
    /// worktree, to try again at the next cleanup.
    Failed(Envelope),
}

/// What [`Supervisor::cleanup`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Cleanup {
    /// Worktree directories removed.
    pub worktrees_removed: usize,
    /// Worktrees of jobs whose server went away, collected into a branch
    /// before they were removed.
    pub worktrees_collected: usize,
    /// Worktrees kept because collecting them failed.
    pub worktrees_kept: usize,
    /// `secondo/*` branches deleted.
    pub branches_deleted: usize,
    /// Branches past their TTL kept for safety or because they were unavailable.
    pub branches_kept: usize,
}

pub struct Supervisor {
    state_dir: PathBuf,
    db: Arc<Db>,
    server_id: String,
    jobs_dir: PathBuf,
    // Atomics, so a config change applies without a restart.
    max_jobs: std::sync::atomic::AtomicUsize,
    idle_timeout_ms: std::sync::atomic::AtomicU64,
    running: Mutex<HashMap<String, Handle>>,
    /// Set when shutdown begins: no job starts after it.
    closing: std::sync::atomic::AtomicBool,
    /// Jobs a caller asked to cancel, so a shutdown that races with that
    /// does not take the credit in the result.
    cancel_asked: Mutex<std::collections::HashSet<String>>,
    /// Calls waiting for a job slot, which shutdown lets clean up.
    waiting: std::sync::atomic::AtomicUsize,
}

impl Supervisor {
    /// Open the state directory, register this server, and mark jobs left
    /// running by servers that went away as failed.
    pub fn open(config: SupervisorConfig) -> Result<Arc<Self>, String> {
        let jobs_dir = config.state_dir.join("jobs");
        std::fs::create_dir_all(&jobs_dir)
            .map_err(|e| format!("could not create {}: {e}", jobs_dir.display()))?;
        let db = Arc::new(Db::open(&config.state_dir.join("state.db"))?);
        let server_id = format!("s-{}", short_id());
        let now = now_ms();
        let host_pid = crate::parent_pid();
        let host_started = host_pid.and_then(crate::start_time);
        let pid = std::process::id();
        db.register_server(
            &server_id,
            pid,
            crate::start_time(pid).as_deref(),
            host_pid,
            host_started.as_deref(),
            now,
        )?;
        sweep_orphans(&db, now);
        Ok(Arc::new(Supervisor {
            state_dir: config.state_dir.clone(),
            db,
            server_id,
            jobs_dir,
            max_jobs: std::sync::atomic::AtomicUsize::new(config.max_jobs.max(1)),
            idle_timeout_ms: std::sync::atomic::AtomicU64::new(duration_ms(config.idle_timeout)),
            running: Mutex::new(HashMap::new()),
            closing: std::sync::atomic::AtomicBool::new(false),
            cancel_asked: Mutex::new(Default::default()),
            waiting: std::sync::atomic::AtomicUsize::new(0),
        }))
    }

    /// The running job whose backend is one of `pids`, the caller's
    /// ancestors: a server inside a job's process tree.
    pub fn running_job_among(&self, pids: &[u32]) -> Option<String> {
        self.db
            .running_job_among(pids, crate::start_time)
            .ok()
            .flatten()
    }

    /// Running jobs allowed across every server.
    pub fn max_jobs(&self) -> usize {
        self.max_jobs.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The inactivity limit.
    pub fn idle_timeout(&self) -> Duration {
        Duration::from_millis(
            self.idle_timeout_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Change the limits while running, after a config change. A lower
    /// `max_jobs` refuses new jobs only; running jobs pick up a new idle
    /// timeout when they next wait for output.
    pub fn set_limits(&self, max_jobs: usize, idle_timeout: Duration) {
        use std::sync::atomic::Ordering::Relaxed;
        self.max_jobs.store(max_jobs.max(1), Relaxed);
        self.idle_timeout_ms
            .store(duration_ms(idle_timeout), Relaxed);
    }

    /// A fresh job ID, for a caller that prepares files before starting.
    pub fn new_job_id(&self) -> String {
        format!("j-{}", short_id())
    }

    /// The directory for a job's files. It exists once this returns.
    pub fn job_dir(&self, id: &str) -> Result<PathBuf, ErrorInfo> {
        let dir = self.jobs_dir.join(id);
        std::fs::create_dir_all(&dir).map_err(|e| {
            ErrorInfo::new(
                ErrorCode::Internal,
                format!("could not create {}: {e}", dir.display()),
            )
        })?;
        Ok(dir)
    }

    /// A file in the directory of a job in the state database, if it
    /// exists. The ID is checked first, so no path escapes the jobs
    /// directory.
    pub fn job_file(&self, id: &str, name: &str) -> Result<Option<PathBuf>, ErrorInfo> {
        self.job_file_and_record(id, name)
            .map(|file| file.map(|(path, _)| path))
    }

    /// A saved file and its job record, for readers that need metadata.
    pub fn job_file_and_record(
        &self,
        id: &str,
        name: &str,
    ) -> Result<Option<(PathBuf, JobRecord)>, ErrorInfo> {
        check_job_id(id)?;
        let record = self.record(id)?;
        let path = self.jobs_dir.join(id).join(name);
        Ok(path.is_file().then_some((path, record)))
    }

    /// Remove what finished delegate and review jobs left behind: worktree
    /// directories of jobs that are no longer running, and, with
    /// `branch_ttl`, the `secondo/<job>` branches of delegate jobs that
    /// finished longer ago than that, still point at the commit secondo made,
    /// and have a saved patch. Blocking; run it off the request path.
    pub fn cleanup(&self, branch_ttl: Option<Duration>) -> Cleanup {
        self.cleanup_with(branch_ttl, FINISHED_WORKTREE_GRACE)
    }

    /// [`Supervisor::cleanup`], removing the worktree of a job only once it
    /// finished `grace` ago.
    pub fn cleanup_with(&self, branch_ttl: Option<Duration>, grace: Duration) -> Cleanup {
        self.cleanup_inner(branch_ttl, grace, None)
    }

    /// [`Supervisor::cleanup`], first handing each leftover worktree of a
    /// finished job to `collector`, which may collect it (for a job whose
    /// server went away before it could) and return the job's new envelope.
    pub fn cleanup_collecting(
        &self,
        branch_ttl: Option<Duration>,
        grace: Duration,
        collector: &OrphanCollector<'_>,
    ) -> Cleanup {
        self.cleanup_inner(branch_ttl, grace, Some(collector))
    }

    fn cleanup_inner(
        &self,
        branch_ttl: Option<Duration>,
        grace: Duration,
        collector: Option<&OrphanCollector<'_>>,
    ) -> Cleanup {
        let grace_ms = i64::try_from(duration_ms(grace)).unwrap_or(i64::MAX);
        let mut report = Cleanup::default();
        let now = now_ms();
        if let Ok(entries) = std::fs::read_dir(self.state_dir.join("worktrees")) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                // The claim lock is held for the whole decision, from
                // reading the owner and its record through collection,
                // removal and the claim's release, so no claimant can come
                // in between and nothing read here goes stale (#318). One
                // held elsewhere means the worktree is busy.
                let Ok(guard) = try_lock_claim(&path) else {
                    continue;
                };
                // Worktrees a live claim holds (a continued delegate job
                // works under the earlier job's name).
                if self.worktree_claimed(&path) {
                    continue;
                }
                let claim = claim_file(&path);
                let id = self
                    .worktree_owner(&path)
                    .unwrap_or_else(|| entry.file_name().to_string_lossy().into_owned());
                let record = self.db.get(&id);
                let stale = match &record {
                    // Finished a while ago: a job the orphan sweep failed
                    // may still be collected by its own server for a moment
                    // (a heartbeat that looks stale after system sleep).
                    Ok(Some(record)) => {
                        record.info.state.is_terminal()
                            && self
                                .db
                                .finished_at(&id)
                                .ok()
                                .flatten()
                                .is_some_and(|t| now.saturating_sub(t) >= grace_ms)
                    }
                    // A job being started has its worktree before its
                    // record: leave young directories alone.
                    Ok(None) => entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age > UNRECORDED_WORKTREE_GRACE),
                    Err(_) => false,
                };
                if !stale {
                    continue;
                }
                // Never trust the worktree's own `.git` file to say where its
                // repository is: the backend could write it.
                match record {
                    Ok(Some(record)) => {
                        // A backend still running (its server died before
                        // stopping it) may still be writing here.
                        if self.backend_running(&id) {
                            continue;
                        }
                        // Hold the worktree while collecting, so another
                        // server's cleanup or a continuation cannot take it.
                        let lock = format!("cleanup-{}", self.server_id);
                        if self.claim_locked(&path, &lock, &guard).is_err() {
                            continue;
                        }
                        let keep = |envelope: &Envelope| {
                            let _ = self.db.replace_envelope(&id, envelope, now_ms());
                            // The claim names the job again, for next time.
                            let _ = std::fs::write(&claim, &id);
                        };
                        match collector.map(|c| c(&record, &job_dir(&self.state_dir, &id), &path)) {
                            Some(Collected::Stored(envelope)) => {
                                if self.db.replace_envelope(&id, &envelope, now_ms()).is_err() {
                                    let _ = std::fs::write(&claim, &id);
                                    continue;
                                }
                                report.worktrees_collected += 1;
                            }
                            Some(Collected::Failed(envelope)) => {
                                keep(&envelope);
                                report.worktrees_kept += 1;
                                continue;
                            }
                            Some(Collected::Nothing) | None => {}
                        }
                        crate::git::remove_worktree(&repository(&record), &path);
                    }
                    _ => {
                        let _ = std::fs::remove_dir_all(&path);
                    }
                }
                // The claim lock stays: unlinking it while a claimant holds
                // it would let another lock a new file at the same path.
                let _ = std::fs::remove_file(&claim);
                drop(guard);
                report.worktrees_removed += 1;
            }
        }
        let Some(ttl) = branch_ttl else {
            return report;
        };
        let before = now.saturating_sub(i64::try_from(duration_ms(ttl)).unwrap_or(i64::MAX));
        for record in self.db.delegates_to_prune(before).unwrap_or_default() {
            let result = record.envelope.as_ref().and_then(|e| e.result.as_ref());
            let branch = result.and_then(|r| r["branch"].as_str());
            let commit = result.and_then(|r| r["commit"].as_str());
            let workspace = Path::new(&record.info.workspace);
            let diff = self.jobs_dir.join(&record.info.id).join("diff.patch");
            let outcome = match (branch, commit) {
                (Some(branch), Some(commit)) => {
                    let repo = repository(&record);
                    let expected_size = result.and_then(|r| r["diff_bytes"].as_u64());
                    let patch_available = || saved_patch_available(&diff, expected_size);
                    match crate::git::prune_branch_if(&repo, branch, commit, patch_available) {
                        // Git may refuse the git directory itself (a bare
                        // repository with safe.bareRepository=explicit).
                        crate::git::BranchPrune::Unavailable if repo != workspace => {
                            crate::git::prune_branch_if(workspace, branch, commit, patch_available)
                        }
                        outcome => outcome,
                    }
                }
                // No branch was made, or the job predates `commit`.
                _ => crate::git::BranchPrune::Missing,
            };
            match outcome {
                crate::git::BranchPrune::Deleted => report.branches_deleted += 1,
                crate::git::BranchPrune::Kept | crate::git::BranchPrune::Unavailable => {
                    report.branches_kept += 1;
                    continue;
                }
                crate::git::BranchPrune::Missing => {}
            }
            // The branch is gone: the stored result stops offering it. Only
            // where git was asked; a job without `commit` was not checked.
            let updated = (branch.is_some() && commit.is_some())
                .then(|| {
                    let deleted = outcome == crate::git::BranchPrune::Deleted;
                    pruned_envelope(&record, &diff, deleted)
                })
                .flatten();
            let _ = self
                .db
                .mark_branch_pruned(&record.info.id, updated.as_ref());
        }
        report
    }

    /// Claim the worktree path `path` for job `job_id`, which will work
    /// there under another job's name. Fails when a running job, or one
    /// still starting, holds it. A claim left by a job that ended is taken
    /// over. Release it with [`Supervisor::release_worktree`].
    pub fn claim_worktree(&self, path: &Path, job_id: &str) -> Result<(), String> {
        self.claim_worktree_held(path, job_id).map(drop)
    }

    /// [`Supervisor::claim_worktree`], keeping the claim lock it was made
    /// under until the returned value is dropped: no claimant and no
    /// cleanup can act on the worktree in the meantime, with no gap after
    /// the claim is written (#342).
    pub fn claim_worktree_held(&self, path: &Path, job_id: &str) -> Result<ClaimLock, String> {
        // One claimant at a time decides: without the lock, two could
        // both find a claim stale and one replace the other's new claim.
        // A lock held elsewhere (another claimant, or cleanup collecting
        // the worktree) means it is in use.
        let lock = try_lock_claim_briefly(path)?;
        self.claim_locked(path, job_id, &lock)?;
        Ok(ClaimLock(lock))
    }

    /// [`Supervisor::claim_worktree`] for a caller already holding the
    /// claim lock.
    fn claim_locked(&self, path: &Path, job_id: &str, _lock: &std::fs::File) -> Result<(), String> {
        let claim = claim_file(path);
        if let Some(parent) = claim.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // The job that worked here before stays named on the next line, so
        // its uncollected work is not lost if the new claimant goes away
        // before it is recorded.
        if self.worktree_claimed(path) {
            return Err("in use".to_string());
        }
        let text = match self.worktree_owner(path).filter(|o| o != job_id) {
            Some(previous) => format!("{job_id}\n{previous}"),
            None => job_id.to_string(),
        };
        // Written aside, then renamed over any stale claim: there is never
        // a moment with no claim naming the earlier job.
        let mut tmp = claim.clone().into_os_string();
        tmp.push(format!(".{}", std::process::id()));
        let tmp = PathBuf::from(tmp);
        std::fs::write(&tmp, text.as_bytes())
            .and_then(|()| std::fs::rename(&tmp, &claim))
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                e.to_string()
            })
    }

    /// Run `remove` and release the claim, both under the claim lock, if
    /// `job_id` still holds the claim on `path`. Nothing is run when
    /// another job took the claim over (#318).
    ///
    /// A lock held elsewhere is waited for on a thread of its own, so the
    /// caller never blocks and a busy lock is not taken for a lost claim
    /// (#342).
    pub fn remove_claimed(path: &Path, job_id: &str, remove: impl FnOnce() + Send + 'static) {
        let (owned, job_id) = (path.to_path_buf(), job_id.to_string());
        let run = move |_lock: std::fs::File| {
            if Self::holds_claim(&owned, &job_id) {
                remove();
                let _ = std::fs::remove_file(claim_file(&owned));
            }
        };
        match try_lock_claim_briefly(path) {
            Ok(lock) => run(lock),
            Err(_) => {
                let path = path.to_path_buf();
                let _ = std::thread::Builder::new().spawn(move || {
                    if let Ok(lock) = lock_claim(&path) {
                        run(lock);
                    }
                });
            }
        }
    }

    /// The job named first in the claim on `path`: the one holding it.
    pub fn claim_holder(path: &Path) -> Option<String> {
        let text = std::fs::read_to_string(claim_file(path)).ok()?;
        let first = text.lines().next()?.trim();
        (!first.is_empty()).then(|| first.to_string())
    }

    /// Whether `job_id` still holds the claim on `path`: another job may
    /// have taken it over after it expired.
    pub fn holds_claim(path: &Path, job_id: &str) -> bool {
        std::fs::read_to_string(claim_file(path))
            .is_ok_and(|t| t.lines().next().map(str::trim) == Some(job_id))
    }

    /// Mark `job_id`'s claim made by [`Supervisor::claim_worktree`] as
    /// fresh, for a claimant that is not recorded yet and is still working.
    /// False when the claim is no longer its own: another job took it over
    /// after it expired, and the caller must stop (#318).
    ///
    /// No claim lock: this runs while a job slot is being admitted, inside
    /// the database's write transaction, and a claimant holding the lock
    /// may be waiting on the database. A failed touch counts as lost.
    pub fn refresh_claim(path: &Path, job_id: &str) -> bool {
        Self::holds_claim(path, job_id)
            && std::fs::File::options()
                .append(true)
                .open(claim_file(path))
                .and_then(|f| f.set_modified(std::time::SystemTime::now()))
                .is_ok()
    }

    /// Release `job_id`'s claim made by [`Supervisor::claim_worktree`]. A
    /// claim another job holds now is left alone, so a release that comes
    /// late or twice cannot drop it (#318).
    pub fn release_worktree(path: &Path, job_id: &str) {
        Self::remove_claimed(path, job_id, || {});
    }

    /// Whether a job's recorded backend process still runs: the same PID
    /// with the same start time. Where neither can be checked (Windows),
    /// the orphan sweep's stop is trusted.
    fn backend_running(&self, id: &str) -> bool {
        let Ok(Some((pid, started))) = self.db.pid_identity(id) else {
            return false;
        };
        cfg!(unix)
            && crate::alive(pid)
            && started.is_none_or(|s| crate::start_time(pid).as_deref() == Some(s.as_str()))
    }

    /// The recorded job a worktree's claim names: the job that last worked
    /// there, since a continued job works under its chain's first job's
    /// name.
    pub fn worktree_owner(&self, path: &Path) -> Option<String> {
        let text = std::fs::read_to_string(claim_file(path)).ok()?;
        text.lines()
            .map(str::trim)
            .find(|c| matches!(self.db.get(c), Ok(Some(_))))
            .map(str::to_string)
    }

    /// Replace a finished job's stored envelope: work collected after the
    /// job ended.
    pub fn store_envelope(&self, id: &str, envelope: &Envelope) -> Result<(), String> {
        self.db.replace_envelope(id, envelope, now_ms())
    }

    /// Whether a live claim holds `path`: its job is running, or has no
    /// record yet and claimed it recently.
    pub fn worktree_claimed(&self, path: &Path) -> bool {
        let claim = claim_file(path);
        let Ok(text) = std::fs::read_to_string(&claim) else {
            return false;
        };
        let id = text.lines().next().unwrap_or_default();
        match self.db.get(id.trim()) {
            // A failed orphan's backend may still be stopping, and writing
            // there, for a while after its job was marked failed (#344).
            Ok(Some(record)) => !record.info.state.is_terminal() || self.backend_running(id.trim()),
            Ok(None) => std::fs::metadata(&claim)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_none_or(|age| age < UNRECORDED_CLAIM_GRACE),
            Err(_) => true,
        }
    }

    /// Where a job's worktree goes.
    pub fn worktree_dir(&self, id: &str) -> PathBuf {
        self.state_dir.join("worktrees").join(id)
    }

    /// Send heartbeats until the supervisor is dropped.
    pub fn spawn_heartbeat(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(db::HEARTBEAT_INTERVAL);
            interval.tick().await;
            loop {
                interval.tick().await;
                let Some(sup) = weak.upgrade() else { break };
                let now = now_ms();
                let _ = sup.db.heartbeat(&sup.server_id, now);
                let db = Arc::clone(&sup.db);
                let _ = tokio::task::spawn_blocking(move || sweep_orphans(&db, now)).await;
            }
        });
    }

    /// Start a job. Fails with `concurrency_limit` when `max_jobs` jobs are
    /// already running across every server.
    pub fn start(self: &Arc<Self>, mut req: JobRequest) -> Result<JobInfo, ErrorInfo> {
        let on_finish = req.on_finish.take();
        match self.start_inner(req, on_finish, false, &|| true) {
            Ok(info) => Ok(info),
            Err(Refused::Error(e)) => Err(e),
            // Handed back only when asked to keep it.
            Err(Refused::Full(..)) => Err(ErrorInfo::new(ErrorCode::Internal, "no job slot")),
        }
    }

    /// [`Supervisor::start`], but when `max_jobs` jobs are running, wait up
    /// to `wait` for one to end (on any server) before failing. Between
    /// tries it calls `keep_waiting`, which can refresh what the caller
    /// holds and returns false to stop (the call was cancelled).
    pub async fn start_waiting(
        self: &Arc<Self>,
        mut req: JobRequest,
        wait: Duration,
        keep_waiting: &(dyn Fn() -> bool + Sync),
    ) -> Result<JobInfo, ErrorInfo> {
        let started = Instant::now();
        let deadline = started + wait;
        let mut on_finish = req.on_finish.take();
        self.waiting
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let result = loop {
            // One last try at the deadline takes a slot freed before it.
            let last = Instant::now() >= deadline;
            // Asked once a slot is found, inside the write transaction: a
            // try that waited for the lock past the deadline, or past a
            // cancel or shutdown, takes no slot.
            // The last try runs at the deadline, so it gets a moment for
            // scheduling; a zero wait has no deadline to keep.
            let admit = || {
                !self.is_closing()
                    && keep_waiting()
                    && (wait.is_zero() || Instant::now() <= deadline + ADMIT_GRACE)
            };
            match self.start_inner(req, on_finish, true, &admit) {
                Ok(info) => break Ok(info),
                Err(Refused::Error(e)) => break Err(e),
                Err(Refused::Full(r, f)) => {
                    (req, on_finish) = (*r, f);
                    if last || !keep_waiting() || self.is_closing() {
                        // The time actually waited, before cleanup: a stop
                        // asked for by `keep_waiting` comes before the
                        // deadline (#346).
                        let waited = Instant::now().saturating_duration_since(started);
                        if let Some(f) = on_finish.take() {
                            f();
                        }
                        break Err(self.full_error((!wait.is_zero()).then_some(waited)));
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    tokio::time::sleep(SLOT_POLL.min(left)).await;
                }
            }
        };
        self.waiting
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        result
    }

    /// Refuse new jobs from now on, and stop calls waiting for a slot,
    /// without cancelling running jobs: for when the client has gone and
    /// [`Supervisor::shutdown`] comes once the requests have drained.
    pub fn close_admission(&self) {
        self.closing
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn is_closing(&self) -> bool {
        self.closing.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The `concurrency_limit` error, after waiting `waited` if given.
    fn full_error(&self, waited: Option<Duration>) -> ErrorInfo {
        let message = match (self.max_jobs(), waited) {
            (1, Some(w)) => format!(
                "1 job was still running after waiting {} s for it to end",
                w.as_secs()
            ),
            (n, Some(w)) => format!(
                "{n} jobs were still running after waiting {} s for one to end",
                w.as_secs()
            ),
            (1, None) => "1 job is already running, the most allowed at once; call again with \
                          wait_for_slot_seconds to wait for it to end"
                .to_string(),
            (n, None) => format!(
                "{n} jobs are already running, the most allowed at once; call again with \
                 wait_for_slot_seconds to wait for one to end"
            ),
        };
        ErrorInfo::new(ErrorCode::ConcurrencyLimit, message)
            .next_step(NextStep::tool("secondo_job_status", serde_json::json!({})))
    }

    /// With `keep_when_full`, a full `max_jobs` hands the request back
    /// instead of failing, so the caller can try again.
    fn start_inner(
        self: &Arc<Self>,
        mut req: JobRequest,
        mut on_finish: Option<OnFinish>,
        keep_when_full: bool,
        admit: &dyn Fn() -> bool,
    ) -> Result<JobInfo, Refused> {
        let cleanup = |on_finish: &mut Option<OnFinish>| {
            if let Some(f) = on_finish.take() {
                f();
            }
        };
        if self.is_closing() {
            cleanup(&mut on_finish);
            return Err(Refused::Error(ErrorInfo::new(
                ErrorCode::Internal,
                "the secondo server is shutting down",
            )));
        }
        let id = req.id.clone().unwrap_or_else(|| self.new_job_id());
        let info = JobInfo {
            id: id.clone(),
            kind: req.kind.clone(),
            state: JobState::Running,
            backend: req.backend.clone(),
            workspace: req.workspace.display().to_string(),
            resolved: req.resolved.clone(),
            session: None,
            host_session: req.host_session.clone(),
            created_at: rfc3339_now(),
            duration_ms: None,
        };
        let inserted = self
            .db
            .insert_job_admitted(&info, &self.server_id, self.max_jobs(), now_ms(), admit)
            .map_err(|e| ErrorInfo::new(ErrorCode::Internal, e));
        let inserted = match inserted {
            Ok(inserted) => inserted,
            Err(e) => {
                cleanup(&mut on_finish);
                return Err(Refused::Error(e));
            }
        };
        if !inserted {
            if keep_when_full {
                return Err(Refused::Full(Box::new(req), on_finish));
            }
            cleanup(&mut on_finish);
            return Err(Refused::Error(self.full_error(None)));
        }

        let job_dir = self.jobs_dir.join(&id);
        if let Err(e) = std::fs::create_dir_all(&job_dir) {
            let envelope = finished(
                &info,
                Instant::now(),
                JobState::Failed,
                Parsed {
                    error: Some(ErrorInfo::new(
                        ErrorCode::Internal,
                        format!("could not create {}: {e}", job_dir.display()),
                    )),
                    ..Parsed::default()
                },
            );
            let _ = self.db.finish(&envelope, now_ms());
            cleanup(&mut on_finish);
            return Err(Refused::Error(envelope.error.unwrap_or_else(|| {
                ErrorInfo::new(ErrorCode::Internal, "could not create the job directory")
            })));
        }

        let cancel = Arc::new(Notify::new());
        let (done_tx, done_rx) = watch::channel(None);
        let (progress_tx, progress_rx) = watch::channel(None);
        let session = Arc::new(Mutex::new(None));
        self.lock_running().insert(
            id.clone(),
            Handle {
                cancel: Arc::clone(&cancel),
                done: done_rx,
                progress: progress_rx,
                session: Arc::clone(&session),
            },
        );

        let sup = Arc::clone(self);
        let job = info.clone();
        tokio::spawn(async move {
            let after_run = req.after_run.take();
            let mut envelope = sup
                .run(job, req, job_dir.clone(), cancel, progress_tx, session)
                .await;
            if let Some(f) = after_run {
                // Keep the completed backend's job info if the collector fails.
                let job = envelope.job.clone();
                envelope = tokio::task::spawn_blocking(move || {
                    f(&mut envelope);
                    envelope
                })
                .await
                .unwrap_or_else(|e| Envelope {
                    job: job.map(|mut job| {
                        job.state = JobState::Failed;
                        job
                    }),
                    ..Envelope::error(ErrorInfo::new(
                        ErrorCode::Internal,
                        format!("collecting the result failed: {e}"),
                    ))
                });
            }
            if let Some(f) = on_finish {
                let _ = tokio::task::spawn_blocking(f).await;
            }
            let _ = std::fs::write(
                job_dir.join("result.json"),
                serde_json::to_vec_pretty(&envelope).unwrap_or_default(),
            );
            let _ = sup.db.finish(&envelope, now_ms());
            sup.lock_running().remove(&id);
            let _ = done_tx.send(Some(envelope));
        });
        Ok(info)
    }

    /// Wait up to `wait` for a job. Returns its final envelope, or a running
    /// envelope when it is still going. `on_progress` gets each new progress
    /// message while waiting.
    pub async fn wait(
        &self,
        id: &str,
        wait: Duration,
        on_progress: impl FnMut(String),
    ) -> Result<Envelope, ErrorInfo> {
        let envelope = self.wait_inner(id, wait, on_progress).await?;
        self.mark_seen(&envelope);
        Ok(envelope)
    }

    /// A finished result returned to the agent is not announced again.
    fn mark_seen(&self, envelope: &Envelope) {
        if let Some(job) = &envelope.job
            && job.state.is_terminal()
        {
            let _ = self.db.mark_announced(&job.id, now_ms());
        }
    }

    async fn wait_inner(
        &self,
        id: &str,
        wait: Duration,
        mut on_progress: impl FnMut(String),
    ) -> Result<Envelope, ErrorInfo> {
        let deadline = tokio::time::Instant::now() + wait;
        let handle = self
            .lock_running()
            .get(id)
            .map(|h| (h.done.clone(), h.progress.clone(), Arc::clone(&h.session)));
        if let Some((mut done, mut progress, session)) = handle {
            let mut progress_open = true;
            loop {
                if let Some(envelope) = done.borrow_and_update().clone() {
                    return Ok(envelope);
                }
                tokio::select! {
                    changed = done.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                    changed = progress.changed(), if progress_open => {
                        if changed.is_err() {
                            progress_open = false;
                        } else if let Some(message) = progress.borrow_and_update().clone() {
                            on_progress(message);
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        let mut record = self.record(id)?;
                        if record.info.state.is_terminal() {
                            return Ok(final_envelope(record));
                        }
                        record.info.session = session.lock().ok().and_then(|s| s.clone());
                        return Ok(Envelope::running(record.info));
                    }
                }
            }
        }
        // Not this server's job, or it just finished: read the database,
        // polling while another server's job runs.
        loop {
            let record = self.record(id)?;
            if record.info.state.is_terminal() {
                return Ok(final_envelope(record));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(Envelope::running(record.info));
            }
            tokio::time::sleep(
                Duration::from_millis(500)
                    .min(deadline.saturating_duration_since(tokio::time::Instant::now())),
            )
            .await;
        }
    }

    /// Cancel a job this server owns and wait for its process tree to die.
    pub async fn cancel(&self, id: &str) -> Result<Envelope, ErrorInfo> {
        self.cancel_asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.to_string());
        let envelope = self.cancel_inner(id).await;
        self.cancel_asked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
        let envelope = envelope?;
        self.mark_seen(&envelope);
        Ok(envelope)
    }

    async fn cancel_inner(&self, id: &str) -> Result<Envelope, ErrorInfo> {
        let handle = self
            .lock_running()
            .get(id)
            .map(|h| (Arc::clone(&h.cancel), h.done.clone()));
        match handle {
            Some((cancel, mut done)) => {
                cancel.notify_one();
                loop {
                    if let Some(envelope) = done.borrow_and_update().clone() {
                        return Ok(envelope);
                    }
                    if done.changed().await.is_err() {
                        break;
                    }
                }
                Ok(self.record(id)?.envelope.unwrap_or_else(|| {
                    Envelope::error(ErrorInfo::new(
                        ErrorCode::Internal,
                        "job ended without a result",
                    ))
                }))
            }
            None => {
                let record = self.record(id)?;
                if record.info.state.is_terminal() {
                    Ok(final_envelope(record))
                } else {
                    Err(ErrorInfo::new(
                        ErrorCode::JobNotOwned,
                        format!(
                            "job {id} belongs to another session's secondo server; cancel it from that session"
                        ),
                    ))
                }
            }
        }
    }

    /// A finished delegate job that continued job `id`, if any.
    pub fn continued_by(&self, id: &str) -> Option<String> {
        self.db.continued_by(id).ok().flatten()
    }

    /// Record a dismissed finding.
    pub fn dismiss(&self, mut d: db::Dismissal) -> Result<(), ErrorInfo> {
        d.at = now_ms();
        self.db
            .add_dismissal(&d)
            .map_err(|e| ErrorInfo::new(ErrorCode::Internal, e))
    }

    /// Remove a dismissal; true if there was one.
    pub fn undismiss(&self, repo: &str, fingerprint: &str) -> Result<bool, ErrorInfo> {
        self.db
            .remove_dismissal(repo, fingerprint)
            .map_err(|e| ErrorInfo::new(ErrorCode::Internal, e))
    }

    /// A repository's dismissals, oldest first.
    pub fn dismissals(&self, repo: &str) -> Result<Vec<db::Dismissal>, ErrorInfo> {
        self.db
            .dismissals(repo)
            .map_err(|e| ErrorInfo::new(ErrorCode::Internal, e))
    }

    /// One job's record.
    pub fn record(&self, id: &str) -> Result<JobRecord, ErrorInfo> {
        match self.db.get(id) {
            Ok(Some(record)) => Ok(record),
            Ok(None) => Err(
                ErrorInfo::new(ErrorCode::JobNotFound, format!("no job with ID {id}"))
                    .next_step(NextStep::tool("secondo_job_status", serde_json::json!({}))),
            ),
            Err(e) => Err(ErrorInfo::new(ErrorCode::Internal, e)),
        }
    }

    /// Refresh saved-patch instructions in a retrieved result. This only
    /// changes the envelope returned to the caller.
    pub async fn with_current_take(&self, mut envelope: Envelope) -> Envelope {
        let (Some(job), Some(result)) = (&envelope.job, &mut envelope.result) else {
            return envelope;
        };
        if job.kind != "delegate" {
            return envelope;
        }
        // Older results may describe a case-only change without its warning.
        if !envelope
            .warnings
            .iter()
            .any(|warning| warning == CASE_ONLY_PATCH_WARNING)
            && let Some(paths) = result["changed_files"].as_array()
            && crate::git::paths_differ_only_by_case(paths.iter().filter_map(Value::as_str))
        {
            envelope.warnings.push(CASE_ONLY_PATCH_WARNING.to_string());
        }
        if !result["take"].is_array() {
            return envelope;
        }
        let diff = self.jobs_dir.join(&job.id).join("diff.patch");
        let expected_size = result["diff_bytes"].as_u64();
        match result.get("branch") {
            // Cleanup recorded a patch command and cleared the branch.
            Some(Value::Null) => {
                if saved_patch_available(&diff, expected_size) {
                    use_saved_patch(result, &diff);
                } else {
                    clear_unavailable_patch(result);
                    for warning in &mut envelope.warnings {
                        if warning.starts_with("branch ") && warning.ends_with(TAKE_DIFF_SUGGESTION)
                        {
                            warning.truncate(warning.len() - TAKE_DIFF_SUGGESTION.len());
                        }
                    }
                    envelope.warnings.push(
                        "The delegate branch is gone and the saved patch is unavailable or incomplete."
                            .to_string(),
                    );
                }
                return envelope;
            }
            Some(Value::String(_)) => {}
            _ => return envelope,
        }
        let (head, recovered_base) = if let Some(commit) = result["commit"].as_str() {
            (commit.to_owned(), None)
        } else if let Some((base, head)) = recovered_take_revisions(result) {
            (head.to_owned(), Some(base.to_owned()))
        } else {
            return envelope;
        };
        let recovered = recovered_base.is_some();
        let workspace = PathBuf::from(&job.workspace);
        let git_dir = result["repository"].as_str().map(PathBuf::from);
        let saved_patch = diff.clone();
        let Ok(Some((missing_head, has_patch))) = tokio::task::spawn_blocking(move || {
            let missing_head = crate::git::commit_is_missing(&workspace, git_dir.as_deref(), &head);
            let missing_revision = missing_head
                || recovered_base.as_deref().is_some_and(|base| {
                    crate::git::commit_is_missing(&workspace, git_dir.as_deref(), base)
                });
            missing_revision.then(|| {
                (
                    missing_head,
                    saved_patch_available(&saved_patch, expected_size),
                )
            })
        })
        .await
        else {
            return envelope;
        };
        // A recovered branch's current tip cannot stand in for the expired head.
        if recovered && missing_head {
            result["branch"] = Value::Null;
        }
        let missing = if missing_head {
            "The collected commit is missing from the repository"
        } else {
            "The starting commit for the recovered take is missing from the repository"
        };
        let warning = if has_patch {
            use_saved_patch(result, &diff);
            format!("{missing}. Take uses the saved patch.")
        } else {
            clear_unavailable_patch(result);
            format!("{missing} and the saved patch is unavailable or incomplete.")
        };
        envelope.warnings.push(warning);
        envelope
    }

    /// Recent jobs, newest first.
    pub fn list(&self, running_only: bool, limit: usize) -> Result<Vec<JobInfo>, ErrorInfo> {
        self.db
            .list(running_only, limit)
            .map(|records| records.into_iter().map(|r| r.info).collect())
            .map_err(|e| ErrorInfo::new(ErrorCode::Internal, e))
    }

    /// The latest progress message of a running job.
    pub fn progress(&self, id: &str) -> Option<String> {
        self.lock_running()
            .get(id)
            .and_then(|h| h.progress.borrow().clone())
    }

    /// Cancel every job this server owns, wait for them to end, and mark
    /// the server record stopped.
    pub async fn shutdown(&self) {
        self.closing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // Calls waiting for a slot notice within one poll and clean up
        // what they prepared (a continuation's claim, say).
        let until = Instant::now() + SLOT_POLL * 4;
        while self.waiting.load(std::sync::atomic::Ordering::SeqCst) > 0 && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Again, for a job that was starting as shutdown began.
        for _ in 0..3 {
            // Tell every job first, so their grace periods overlap.
            let ids: Vec<String> = self
                .lock_running()
                .iter()
                .map(|(id, handle)| {
                    handle.cancel.notify_one();
                    id.clone()
                })
                .collect();
            if ids.is_empty() {
                break;
            }
            for id in ids {
                let _ = tokio::time::timeout(Duration::from_secs(10), self.cancel_inner(&id)).await;
            }
        }
        let _ = self.db.stop_server(&self.server_id, now_ms());
    }

    fn lock_running(&self) -> std::sync::MutexGuard<'_, HashMap<String, Handle>> {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn run(
        &self,
        info: JobInfo,
        req: JobRequest,
        job_dir: PathBuf,
        cancel: Arc<Notify>,
        progress: watch::Sender<Option<String>>,
        session: Arc<Mutex<Option<SessionInfo>>>,
    ) -> Envelope {
        let started = Instant::now();
        let mut parser = req.parser;
        let mut tree = match Tree::spawn(&req.spec) {
            Ok(tree) => tree,
            Err(e) => {
                return finished(
                    &info,
                    started,
                    JobState::Failed,
                    Parsed {
                        error: Some(ErrorInfo::new(
                            ErrorCode::BackendFailed,
                            format!("could not start {}: {e}", req.spec.program.display()),
                        )),
                        ..Parsed::default()
                    },
                );
            }
        };
        if let Some(pid) = tree.pid() {
            let started = tokio::task::spawn_blocking(move || crate::start_time(pid))
                .await
                .ok()
                .flatten();
            let _ = self.db.set_pid(&info.id, pid, started.as_deref());
        }

        if let (Some(input), Some(mut stdin)) = (req.spec.stdin.as_ref(), tree.child.stdin.take()) {
            let input = input.clone();
            tokio::spawn(async move {
                let _ = stdin.write_all(input.as_bytes()).await;
                let _ = stdin.shutdown().await;
            });
        }
        // Shared, so the tail is still there when a process the backend
        // left behind keeps stderr open and the reader is given up on.
        let stderr_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
        let stderr_task = tree.child.stderr.take().map(|mut stderr| {
            let tail = Arc::clone(&stderr_bytes);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut tail = tail
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    tail.extend_from_slice(&buf[..n]);
                    if tail.len() > STDERR_TAIL_BYTES * 2 {
                        let cut = tail.len() - STDERR_TAIL_BYTES;
                        tail.drain(..cut);
                    }
                }
            })
        });

        let mut log = tokio::fs::File::create(job_dir.join("log.jsonl"))
            .await
            .ok();
        let deadline = tokio::time::Instant::now() + req.timeout;
        let mut stopped = None;
        let mut parser_panicked = false;
        let mut invalid_stdout_lines = 0;
        // The backend's exit status, once it has exited by itself.
        let mut exited: Option<std::process::ExitStatus> = None;
        // Set when the backend exits before its stdout closes: stdout is
        // read until then, and no longer.
        let mut drain_until: Option<tokio::time::Instant> = None;
        let mut drain_cut = false;
        let mut drained = 0usize;
        // Set once a read after the exit found nothing there to read:
        // all the backend had written by then has been read.
        let mut caught_up = false;
        let mut wait_failed = false;
        if let Some(stdout) = tree.child.stdout.take() {
            let mut stdout = BufReader::new(stdout);
            // Cleared only after a line is used: a read that another arm
            // of the select interrupts leaves its bytes here, and the next
            // read goes on from them.
            let mut line = Vec::new();
            loop {
                let mut last = false;
                // Set when this turn of the loop read nothing new.
                let mut no_read = false;
                if let Some(until) = drain_until {
                    // The backend has exited: neither the job timeout nor
                    // the idle timeout applies to it any more.
                    // A cancel does not either: the exit already seen is
                    // the job's outcome, and what the backend wrote is
                    // read, for at most `DRAIN_GRACE`.
                    // What is there to read when the backend exits is
                    // read however long writing the log and parsing take,
                    // and never dropped for the time: the time bound
                    // starts once a read finds nothing there, and is on
                    // what comes after, from a process that held the pipe.
                    // The size, and then the time, are checked on every
                    // turn, not left to the timer: a read that is ready is
                    // taken before the timer is looked at, so a process
                    // that keeps writing would be read from for good. One
                    // buffer at a time, so a line with no end is bounded
                    // too.
                    let now = tokio::time::Instant::now();
                    if drained >= DRAIN_MAX_BYTES {
                        drain_cut = true;
                        last = true;
                    } else if !caught_up
                        && tokio::time::timeout(Duration::ZERO, stdout.fill_buf())
                            .await
                            .is_err()
                    {
                        caught_up = true;
                        drain_until = Some(until.max(now + DRAIN_GRACE));
                        no_read = true;
                    } else if caught_up && now >= until {
                        drain_cut = true;
                        last = true;
                    } else {
                        // Before that, the read is of what the check above
                        // found, and does not wait.
                        let until = if caught_up { until } else { now + DRAIN_GRACE };
                        let read = tokio::time::timeout_at(until, stdout.fill_buf()).await;
                        match read {
                            Err(_) => {
                                drain_cut = true;
                                last = true;
                            }
                            Ok(Err(_)) => last = true,
                            Ok(Ok([])) => last = true,
                            Ok(Ok(buffer)) => {
                                let room = DRAIN_MAX_BYTES - drained;
                                let (take, whole) = match buffer.iter().position(|b| *b == b'\n') {
                                    Some(at) if at < room => (at + 1, true),
                                    _ => (buffer.len().min(room), false),
                                };
                                line.extend_from_slice(&buffer[..take]);
                                stdout.consume(take);
                                drained += take;
                                // The rest of the line comes next turn.
                                no_read = !whole;
                            }
                        }
                    }
                } else {
                    tokio::select! {
                        biased;
                        // The job ends when the backend exits, not when
                        // its stdout closes: a process it started can hold
                        // the pipe open long after (#590). Before the read,
                        // which a process that keeps writing would always
                        // win; the lines not yet read are read below.
                        // Before the cancel and the timeout too: a backend
                        // that has exited by itself was not stopped, even
                        // when both are seen at once, as after the machine
                        // slept.
                        status = tree.child.wait(), if !wait_failed => {
                            match status {
                                Ok(status) => exited = Some(status),
                                Err(_) => wait_failed = true,
                            }
                            no_read = true;
                        }
                        _ = cancel.notified() => {
                            stopped = Some(StopReason::Cancelled);
                            last = true;
                        }
                        _ = tokio::time::sleep_until(deadline) => {
                            stopped = Some(StopReason::Timeout);
                            last = true;
                        }
                        next = tokio::time::timeout(self.idle_timeout(), stdout.read_until(b'\n', &mut line)) => match next {
                            Err(_) => {
                                stopped = Some(StopReason::Idle);
                                last = true;
                            }
                            Ok(Ok(0) | Err(_)) => last = true,
                            Ok(Ok(_)) => {}
                        },
                    }
                }
                // A cancel or a timeout can be seen before an exit that
                // came first, since the exit is reported through a signal:
                // ask once more, and the exit is the outcome.
                if exited.is_none()
                    && stopped.is_some()
                    && let Ok(Some(status)) = tree.child.try_wait()
                {
                    exited = Some(status);
                    stopped = None;
                    last = false;
                    no_read = true;
                }
                if exited.is_some() && drain_until.is_none() {
                    // Kills what the backend left in its group, a holder
                    // of stdout included. Once, and now: the group's ID is
                    // free for another process afterwards.
                    tree.reap();
                    // Waited on, so the PID may go to another process
                    // (#397).
                    let _ = self.db.clear_pid(&info.id);
                    drain_until = Some(tokio::time::Instant::now() + DRAIN_GRACE);
                }
                if no_read {
                    continue;
                }
                // On the way out, bytes with no newline yet are a line too:
                // output is never dropped.
                if last && line.is_empty() {
                    break;
                }
                // Keep the old CRLF and trailing newline handling, but save
                // the bytes even when the line cannot be parsed.
                let bytes = line
                    .strip_suffix(b"\r\n")
                    .or_else(|| line.strip_suffix(b"\n"))
                    .unwrap_or(&line);
                if let Some(file) = log.as_mut() {
                    let _ = file.write_all(bytes).await;
                    let _ = file.write_all(b"\n").await;
                }
                match std::str::from_utf8(bytes) {
                    Err(_) => invalid_stdout_lines += 1,
                    Ok(text) => {
                        let parsed = catch_unwind(AssertUnwindSafe(|| {
                            if let Some(message) = parser.line(text) {
                                let _ = progress.send(Some(message));
                            }
                            if let Ok(mut s) = session.lock()
                                && s.is_none()
                            {
                                *s = parser.session();
                            }
                        }));
                        if parsed.is_err() {
                            parser_panicked = true;
                            break;
                        }
                    }
                }
                line.clear();
                if last {
                    break;
                }
            }
        }

        // Set when the backend closed its stdout and then did not exit in
        // `EXIT_GRACE`, with the job timeout still ahead.
        let mut closed_without_exit = false;
        if exited.is_none() && stopped.is_none() && !parser_panicked {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let remaining = left.min(EXIT_GRACE);
            // The exit first, as in the loop above: seen together with a
            // cancel or the timeout, it is the outcome.
            tokio::select! {
                biased;
                status = tree.child.wait() => {
                    if let Ok(status) = status {
                        exited = Some(status);
                    }
                }
                _ = cancel.notified() => stopped = Some(StopReason::Cancelled),
                _ = tokio::time::sleep(remaining) => {
                    stopped = Some(StopReason::Timeout);
                    closed_without_exit = left > EXIT_GRACE;
                }
            }
            if stopped.is_some()
                && let Ok(Some(status)) = tree.child.try_wait()
            {
                exited = Some(status);
                stopped = None;
                closed_without_exit = false;
            }
        }
        // A backend stopped for a timeout after it wrote the event that
        // ends its run has produced its result: the job is that result,
        // not a timeout (#590). A cancelled job stays cancelled.
        let mut stopped_after_result = None;
        if !parser_panicked && let Some(reason @ (StopReason::Idle | StopReason::Timeout)) = stopped
        {
            match catch_unwind(AssertUnwindSafe(|| parser.complete())) {
                Ok(true) => {
                    stopped_after_result = Some(reason);
                    stopped = None;
                }
                Ok(false) => {}
                Err(_) => parser_panicked = true,
            }
        }
        // Where the backend exited in the loop above, its group is already
        // killed, and is not signalled again: by now its ID may belong to
        // another process.
        if drain_until.is_none() {
            if stopped.is_some() || stopped_after_result.is_some() || parser_panicked {
                tree.kill(KILL_GRACE).await;
            }
            tree.reap();
        }
        // Waited on: the PID may now go to another process, which cleanup
        // would take for this backend still running (#397).
        if matches!(tree.child.try_wait(), Ok(Some(_))) {
            let _ = self.db.clear_pid(&info.id);
        }
        if let Some(file) = log.as_mut() {
            let _ = file.flush().await;
        }
        // The exit code of a backend that exited by itself. One that
        // secondo stopped has none to report.
        let code = if stopped.is_none() && stopped_after_result.is_none() {
            exited.and_then(|status| status.code())
        } else {
            None
        };
        #[cfg(unix)]
        let signal = if stopped.is_none() && stopped_after_result.is_none() {
            exited.and_then(|status| std::os::unix::process::ExitStatusExt::signal(&status))
        } else {
            None
        };
        #[cfg(not(unix))]
        let signal: Option<i32> = None;

        // One deadline for both streams: stderr gets what is left of the
        // time stdout was read for after the exit, so a process holding
        // both keeps the job no longer than one holding either.
        if let Some(task) = stderr_task {
            let mut task = task;
            let until = drain_until.unwrap_or_else(|| tokio::time::Instant::now() + DRAIN_GRACE);
            if tokio::time::timeout_at(until, &mut task).await.is_err() {
                task.abort();
            }
        }
        let stderr_tail = {
            let tail = stderr_bytes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let start = tail.len().saturating_sub(STDERR_TAIL_BYTES);
            String::from_utf8_lossy(&tail[start..]).into_owned()
        };
        let exit = Exit {
            code,
            stderr_tail,
            stopped,
        };
        let mut parsed = catch_unwind(AssertUnwindSafe(|| {
            // A parser that panicked while reading output must not run again.
            (!parser_panicked).then(|| parser.finish(&exit))
        }))
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            let phase = if parser_panicked {
                "while reading stdout"
            } else {
                "while finishing"
            };
            let message = format!(
                "the backend output parser panicked {phase}. Raw backend stdout is at secondo://jobs/{}/log",
                info.id
            );
            let mut failure = Parsed {
                session: session
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
                ..Parsed::default()
            };
            if stopped.is_some() {
                // Keep the original cancellation or timeout as the job outcome.
                failure.warnings.push(message);
            } else {
                failure.error = Some(ErrorInfo::new(ErrorCode::Internal, message));
            }
            failure
        });
        if invalid_stdout_lines > 0 {
            let unit = if invalid_stdout_lines == 1 {
                "line"
            } else {
                "lines"
            };
            parsed.warnings.push(format!(
                "skipped {invalid_stdout_lines} {unit} of backend stdout with invalid UTF-8"
            ));
        }
        if let Some(signal) = signal {
            parsed
                .warnings
                .push(format!("the backend process was ended by signal {signal}"));
        }
        if drain_cut {
            parsed.warnings.push(format!(
                "a process the backend started still held its output open after the backend \
                 exited; reading stopped after {} seconds or {} MiB, and that process may still \
                 be running",
                DRAIN_GRACE.as_secs(),
                DRAIN_MAX_BYTES / (1024 * 1024)
            ));
        }
        match stopped_after_result {
            Some(StopReason::Idle) => parsed.warnings.push(format!(
                "the backend wrote its final result but did not exit; it was stopped after {} \
                 seconds without output",
                self.idle_timeout().as_secs()
            )),
            Some(_) if closed_without_exit => parsed.warnings.push(format!(
                "the backend wrote its final result and closed its output but did not exit; it \
                 was stopped after {} seconds",
                EXIT_GRACE.as_secs()
            )),
            Some(_) => parsed.warnings.push(format!(
                "the backend wrote its final result but did not exit; it was stopped at the \
                 job's {} second timeout",
                req.timeout.as_secs()
            )),
            None => {}
        }
        let state = match stopped {
            Some(StopReason::Cancelled) => {
                // A server shutting down cancels its jobs: say so, so a host
                // does not tell the user they cancelled it (#328).
                let asked = self
                    .cancel_asked
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains(&info.id);
                let message = if self.closing.load(std::sync::atomic::Ordering::SeqCst) && !asked {
                    "the secondo server stopped this job when it shut down; no one called \
                     secondo_job_cancel"
                } else {
                    "the job was cancelled"
                };
                parsed.error = Some(ErrorInfo::new(ErrorCode::JobCancelled, message));
                JobState::Cancelled
            }
            Some(StopReason::Timeout) => {
                let message = if closed_without_exit {
                    format!(
                        "the backend closed its output but did not exit within {} seconds, and \
                         was stopped; any partial output is included",
                        EXIT_GRACE.as_secs()
                    )
                } else {
                    format!(
                        "the job hit its {} second timeout; any partial output is included",
                        req.timeout.as_secs()
                    )
                };
                parsed.error = Some(ErrorInfo::new(ErrorCode::JobTimeout, message));
                JobState::TimedOut
            }
            Some(StopReason::Idle) => {
                parsed.error = Some(ErrorInfo::new(
                    ErrorCode::JobTimeout,
                    format!(
                        "the backend printed nothing for {} seconds; any partial output is \
                         included. A backend that reasons at length can be quiet that long: \
                         if it was still working, raise idle_timeout_seconds in the user \
                         config, or SECONDO_IDLE_TIMEOUT_SECONDS, which wins where set",
                        self.idle_timeout().as_secs()
                    ),
                ));
                JobState::TimedOut
            }
            None if parsed.error.is_some() => JobState::Failed,
            None => JobState::Completed,
        };
        finished(&info, started, state, parsed)
    }
}

fn finished(info: &JobInfo, started: Instant, state: JobState, parsed: Parsed) -> Envelope {
    let mut job = info.clone();
    job.state = state;
    job.duration_ms = Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
    if parsed.session.is_some() {
        job.session = parsed.session;
    }
    if job.resolved.model.is_none() {
        job.resolved.model = parsed.model;
    }
    Envelope {
        ok: state == JobState::Completed,
        job: Some(job),
        result: parsed.result,
        raw: parsed.raw,
        usage: parsed.usage,
        warnings: parsed.warnings,
        error: parsed.error,
        next_step: None,
    }
}

/// A finished job's stored envelope, or one built for it.
fn final_envelope(record: JobRecord) -> Envelope {
    match record.envelope {
        Some(envelope) => envelope,
        None => orphan_envelope(&record),
    }
}

/// The envelope for a job whose server went away while it ran.
/// Fail the jobs of servers that went away, and kill the process groups
/// they left, but only where the PID still belongs to the same process.
fn sweep_orphans(db: &Db, now: i64) {
    sweep_orphans_with(db, now, crate::stop_group);
}

/// [`sweep_orphans`], stopping a group with `stop`.
fn sweep_orphans_with(db: &Db, now: i64, stop: impl Fn(u32)) {
    // A server with a stale heartbeat is kept when its PID still runs with
    // the start time it registered (#586). An exited server that was not
    // reaped keeps its PID and start time, so `running` is asked, not
    // `alive`. Windows keeps the heartbeat rule alone: `alive` cannot tell
    // there.
    let server_started = |pid| {
        (cfg!(unix) && crate::running(pid))
            .then(|| crate::start_time(pid))
            .flatten()
    };
    let Ok(orphans) = db.fail_orphans(now, orphan_envelope, crate::alive, server_started) else {
        return;
    };
    for o in orphans {
        if let (Some(pid), Some(started)) = (o.pid, o.pid_started.as_deref())
            && crate::alive(pid)
            && crate::start_time(pid).as_deref() == Some(started)
        {
            stop(pid);
        }
    }
}

fn orphan_envelope(record: &JobRecord) -> Envelope {
    let mut info = record.info.clone();
    info.state = JobState::Failed;
    let mut warnings = Vec::new();
    if let Some(pid) = record.pid {
        warnings.push(format!(
            "the backend process group (PID {pid}) was stopped if it was still running"
        ));
    }
    Envelope {
        ok: false,
        job: Some(info),
        result: None,
        raw: None,
        usage: None,
        warnings,
        error: Some(ErrorInfo::new(
            ErrorCode::BackendFailed,
            "the secondo server that ran this job exited before it finished",
        )),
        next_step: None,
    }
}

/// The default state directory: `$XDG_STATE_HOME/secondo` on Linux,
/// `~/Library/Application Support/secondo` on macOS, `%LOCALAPPDATA%\secondo`
/// on Windows. `SECONDO_STATE_DIR` overrides it and must be absolute: a
/// relative one would put each server's jobs under its own working directory.
pub fn default_state_dir() -> Result<PathBuf, String> {
    state_dir_from(
        std::env::var_os("SECONDO_STATE_DIR").filter(|v| !v.is_empty()),
        platform_state_dir(),
    )
}

fn state_dir_from(
    env: Option<std::ffi::OsString>,
    platform: Option<PathBuf>,
) -> Result<PathBuf, String> {
    if let Some(dir) = env {
        let dir = PathBuf::from(dir);
        if !dir.is_absolute() {
            return Err(format!(
                "SECONDO_STATE_DIR must be an absolute path, not {}",
                dir.display()
            ));
        }
        return Ok(dir);
    }
    platform.map(|d| d.join("secondo")).ok_or_else(|| {
        "no state directory could be determined; set SECONDO_STATE_DIR or HOME".to_string()
    })
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// The user's home directory, from `HOME` or, on Windows, `USERPROFILE`.
pub fn home_dir() -> Option<PathBuf> {
    env_dir("HOME").or_else(|| {
        if cfg!(windows) {
            env_dir("USERPROFILE")
        } else {
            None
        }
    })
}

fn platform_state_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        env_dir("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        home_dir().map(|h| h.join("Library").join("Application Support"))
    } else {
        env_dir("XDG_STATE_HOME").or_else(|| home_dir().map(|h| h.join(".local").join("state")))
    }
}

/// The longest job ID accepted from a caller.
const MAX_JOB_ID_LEN: usize = 64;

/// Refuse a caller-supplied job ID that secondo could not have made:
/// empty, too long, or with characters other than ASCII letters, digits
/// and `-`. A long ID is cut in the message.
pub fn check_job_id(id: &str) -> Result<(), ErrorInfo> {
    let ok = !id.is_empty()
        && id.len() <= MAX_JOB_ID_LEN
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if ok {
        return Ok(());
    }
    let shown: String = id.chars().take(MAX_JOB_ID_LEN).collect();
    let more = if shown.len() < id.len() { "..." } else { "" };
    Err(ErrorInfo::new(
        ErrorCode::InvalidArgument,
        format!("{shown:?}{more} is not a job ID"),
    ))
}

/// The job directory for a job ID.
pub fn job_dir(state_dir: &Path, id: &str) -> PathBuf {
    state_dir.join("jobs").join(id)
}

fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn rfc3339_now() -> String {
    time::OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .unwrap_or_else(|_| time::OffsetDateTime::now_utc())
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn duration_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(1)
}

/// Where to run git for a delegate job's cleanup: the repository's git
/// directory as the result recorded it, since a job started from a linked
/// worktree outlives that worktree; else the workspace.
fn repository(record: &JobRecord) -> PathBuf {
    record
        .envelope
        .as_ref()
        .and_then(|e| e.result.as_ref())
        .and_then(|r| r["repository"].as_str())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from(&record.info.workspace))
}

/// Render the saved patch as a literal argument in both supported shells.
/// When their spellings differ, put the command for this platform first.
fn saved_patch_take(diff: &Path) -> (Vec<String>, Option<&'static str>) {
    let path = diff.to_string_lossy();
    let posix = format!("'{}'", path.replace('\'', "'\"'\"'"));
    let mut powershell = String::from("'");
    for ch in path.chars() {
        // PowerShell also recognizes these smart quotes as delimiters.
        if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            powershell.push(ch);
        }
        powershell.push(ch);
    }
    powershell.push('\'');

    // From a subdirectory, plain git apply skips paths outside it.
    let apply =
        |argument| format!("git -C \"$(git rev-parse --show-toplevel)\" apply -- {argument}");
    if posix == powershell {
        (vec![apply(posix)], None)
    } else if cfg!(windows) {
        (
            vec![apply(powershell), apply(posix)],
            Some("Use the first command in PowerShell and the second in a POSIX shell."),
        )
    } else {
        (
            vec![apply(posix), apply(powershell)],
            Some("Use the first command in a POSIX shell and the second in PowerShell."),
        )
    }
}

/// Advisory for saved or cumulative delegate patches with case-only paths.
pub const CASE_ONLY_PATCH_WARNING: &str = "The changes include paths that differ only by case. \
    Git apply can reject patches with those paths on a case-insensitive checkout. \
    For a case-only rename, use the cherry-pick option if it is listed, or apply the patch \
    in a case-sensitive checkout.";

// A branch recovered after an interruption has no recorded `commit` for
// pruning, but its Git diff command can still pin both revisions.
fn recovered_take_revisions(result: &Value) -> Option<(&str, &str)> {
    let [command] = result["take"].as_array()?.as_slice() else {
        return None;
    };
    let (diff, _) = command.as_str()?.split_once(" | ")?;
    let mut args = diff.strip_prefix("git diff ")?.split_whitespace().rev();
    let head = args.next()?;
    let base = result["chain_base"]
        .as_str()
        .or_else(|| result["base"].as_str())?;
    (args.next()? == base).then_some((base, head))
}

fn saved_patch_available(path: &Path, expected_size: Option<u64>) -> bool {
    path.metadata().is_ok_and(|metadata| {
        metadata.is_file()
            && metadata.len() > 0
            && expected_size.is_none_or(|size| size == metadata.len())
            && std::fs::File::open(path).is_ok()
    })
}

fn use_saved_patch(result: &mut Value, diff: &Path) {
    let (take, shell_note) = saved_patch_take(diff);
    // The saved diff starts from this job's own base. A continuation
    // patch expects the earlier job's result to be present.
    let mut take_note = if let Some(earlier) = result["continued_from"].as_str() {
        format!(
            "The diff starts from the result of job {earlier}, so apply it to a tree that \
             already has that job's changes."
        )
    } else if result["includes_uncommitted"].as_bool() == Some(true) {
        "The diff starts from a snapshot of your uncommitted changes, so apply it to a \
         tree that still has them."
            .to_string()
    } else {
        String::new()
    };
    if let Some(shell_note) = shell_note {
        if !take_note.is_empty() {
            take_note.push(' ');
        }
        take_note.push_str(shell_note);
    }
    result["take_note"] = serde_json::json!((!take_note.is_empty()).then_some(take_note));
    result["take"] = serde_json::json!(take);
    result["take_uses_saved_patch"] = Value::Bool(true);
}

fn clear_unavailable_patch(result: &mut Value) {
    result["take"] = Value::Null;
    result["take_note"] = Value::Null;
    result["diff"] = Value::Null;
    if let Some(fields) = result.as_object_mut() {
        fields.remove("take_uses_saved_patch");
    }
}

const TAKE_DIFF_SUGGESTION: &str = "; take the diff instead";

/// A delegate result whose branch cleanup deleted, or that was gone
/// already: `branch` is null and `take` applies the whole patch from the
/// job's directory (the diff resource refuses one over 1 MiB).
fn pruned_envelope(record: &JobRecord, diff: &Path, deleted: bool) -> Option<Envelope> {
    let mut envelope = record.envelope.clone()?;
    let result = envelope.result.as_mut()?;
    let branch = result["branch"].as_str()?.to_string();
    // An explicit null take can describe a chain with no net changes.
    let offer_patch = !result.get("take").is_some_and(serde_json::Value::is_null);
    if offer_patch {
        use_saved_patch(result, diff);
    }
    result["branch"] = serde_json::Value::Null;
    let reason = if deleted {
        "was deleted by cleanup after branch_ttl_days"
    } else {
        "no longer exists"
    };
    let suggestion = if offer_patch {
        TAKE_DIFF_SUGGESTION
    } else {
        ""
    };
    envelope
        .warnings
        .push(format!("branch {branch} {reason}{suggestion}"));
    Some(envelope)
}

#[cfg(all(test, unix))]
mod sweep_tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    /// A database with one running job. Its backend is a live `sleep` in
    /// its own process group. Its server is recorded with this test
    /// process's PID, `server_started` as that process's start time, and a
    /// heartbeat older than `SERVER_STALE_MS`.
    fn job_of_a_stale_server(
        dir: &Path,
        server_started: &str,
        now: i64,
    ) -> (Db, std::process::Child) {
        let db = Db::open(&dir.join("state.db")).unwrap();
        let then = now - db::SERVER_STALE_MS - 1;
        db.register_server(
            "s-stale",
            std::process::id(),
            Some(server_started),
            None,
            None,
            then,
        )
        .unwrap();
        let info = JobInfo {
            id: "j-1".to_string(),
            kind: "ask".to_string(),
            state: JobState::Running,
            backend: "claude".to_string(),
            workspace: dir.display().to_string(),
            resolved: Resolved::default(),
            session: None,
            host_session: None,
            created_at: rfc3339_now(),
            duration_ms: None,
        };
        assert!(
            db.insert_job_within_limit(&info, "s-stale", 9, then)
                .unwrap()
        );
        let child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let started = crate::start_time(child.id());
        assert!(started.is_some(), "the backend's start time");
        db.set_pid("j-1", child.id(), started.as_deref()).unwrap();
        (db, child)
    }

    /// Run the sweep and return the PIDs it asked to stop.
    fn sweep(db: &Db, now: i64, child: &mut std::process::Child) -> Vec<u32> {
        let stopped = Mutex::new(Vec::new());
        sweep_orphans_with(db, now, |pid| stopped.lock().unwrap().push(pid));
        child.kill().unwrap();
        child.wait().unwrap();
        stopped.into_inner().unwrap()
    }

    /// #586: a server whose heartbeat is stale but whose process is alive
    /// with the recorded start time (a machine that slept, a starved
    /// server) keeps its job, and the job's backend is not stopped.
    #[test]
    fn the_sweep_leaves_the_job_of_a_live_server_with_a_stale_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_ms();
        let me = crate::start_time(std::process::id()).expect("this process's start time");
        let (db, mut child) = job_of_a_stale_server(dir.path(), &me, now);
        let stopped = sweep(&db, now, &mut child);
        assert_eq!(stopped, Vec::<u32>::new(), "the backend was stopped");
        assert_eq!(
            db.get("j-1").unwrap().unwrap().info.state,
            JobState::Running
        );
    }

    /// #586: a server that exited but was not reaped still has its PID and
    /// start time. It is gone once its heartbeat is stale.
    #[test]
    fn the_sweep_fails_the_job_of_a_stale_server_that_is_a_zombie() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_ms();
        let mut server = std::process::Command::new("true").spawn().unwrap();
        for _ in 0..100 {
            if !crate::running(server.id()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(crate::alive(server.id()), "not reaped yet");
        let started = crate::start_time(server.id()).expect("a zombie's start time");
        let (db, mut child) = job_of_a_stale_server(dir.path(), &started, now);
        db.register_server(
            "s-stale",
            server.id(),
            Some(&started),
            None,
            None,
            now - db::SERVER_STALE_MS - 1,
        )
        .unwrap();
        let pid = child.id();
        let stopped = sweep(&db, now, &mut child);
        server.wait().unwrap();
        assert_eq!(stopped, [pid]);
        assert_eq!(db.get("j-1").unwrap().unwrap().info.state, JobState::Failed);
    }

    /// #586: the server's PID is alive, but with another start time, so it
    /// belongs to a later process. The server is gone: its job is failed
    /// and its backend stopped.
    #[test]
    fn the_sweep_fails_the_job_of_a_stale_server_whose_pid_was_reused() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_ms();
        let (db, mut child) = job_of_a_stale_server(dir.path(), "an earlier process", now);
        let pid = child.id();
        let stopped = sweep(&db, now, &mut child);
        assert_eq!(stopped, [pid]);
        assert_eq!(db.get("j-1").unwrap().unwrap().info.state, JobState::Failed);
    }
}

#[cfg(test)]
mod state_dir_tests {
    use super::*;

    fn waiting_job(
        sup: &Supervisor,
        workspace: &Path,
    ) -> (
        JobInfo,
        watch::Sender<Option<Envelope>>,
        watch::Sender<Option<String>>,
    ) {
        let info = JobInfo {
            id: sup.new_job_id(),
            kind: "review".to_string(),
            state: JobState::Running,
            backend: "claude".to_string(),
            workspace: workspace.display().to_string(),
            resolved: Resolved::default(),
            session: None,
            host_session: None,
            created_at: rfc3339_now(),
            duration_ms: None,
        };
        assert!(
            sup.db
                .insert_job_within_limit(&info, &sup.server_id, sup.max_jobs(), now_ms())
                .unwrap()
        );

        let (done_tx, done) = watch::channel(None);
        let (progress_tx, progress) = watch::channel(None);
        sup.lock_running().insert(
            info.id.clone(),
            Handle {
                cancel: Arc::new(Notify::new()),
                done,
                progress,
                session: Arc::new(Mutex::new(None)),
            },
        );
        (info, done_tx, progress_tx)
    }

    #[tokio::test]
    async fn wait_deadline_returns_a_terminal_envelope_before_notification() {
        let dir = tempfile::tempdir().unwrap();
        let sup = Supervisor::open(SupervisorConfig::new(dir.path().join("state"))).unwrap();
        // Completion writes the database before removing the handle and
        // publishing the envelope. Keep both senders open at that point.
        let (info, done_tx, progress_tx) = waiting_job(&sup, dir.path());
        let failure = finished(
            &info,
            Instant::now(),
            JobState::Failed,
            Parsed {
                error: Some(ErrorInfo::new(
                    ErrorCode::BackendFailed,
                    "claude exited with code 143",
                )),
                ..Parsed::default()
            },
        );
        sup.db.finish(&failure, now_ms()).unwrap();

        let outcome = sup.wait(&info.id, Duration::ZERO, |_| {}).await.unwrap();
        drop((done_tx, progress_tx));
        assert_eq!(outcome, failure);
    }

    #[tokio::test]
    async fn a_closed_progress_channel_only_wakes_for_the_result() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::task::{Context, Poll, Wake, Waker};

        #[derive(Default)]
        struct TestWake(AtomicBool);

        impl Wake for TestWake {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }

            fn wake_by_ref(self: &Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let sup = Supervisor::open(SupervisorConfig::new(dir.path().join("state"))).unwrap();
        let (info, done_tx, progress_tx) = waiting_job(&sup, dir.path());
        progress_tx.send(Some("collecting".to_string())).unwrap();
        drop(progress_tx);

        // Spawn to give the waiter a cooperative budget. A loop on the
        // closed channel exhausts that budget and reschedules itself.
        tokio::spawn(async move {
            let woke = Arc::new(TestWake::default());
            let waker = Waker::from(Arc::clone(&woke));
            let completion = finished(
                &info,
                Instant::now(),
                JobState::Completed,
                Parsed::default(),
            );
            let mut messages = Vec::new();
            {
                let mut wait = std::pin::pin!(sup.wait(&info.id, Duration::from_secs(60), |m| {
                    messages.push(m);
                }));
                assert!(
                    wait.as_mut()
                        .poll(&mut Context::from_waker(&waker))
                        .is_pending()
                );
                // Tokio delivers a cooperative wake after the task yields.
                tokio::task::yield_now().await;
                assert!(
                    !woke.0.load(Ordering::Relaxed),
                    "a closed progress channel woke the waiter"
                );

                sup.db.finish(&completion, now_ms()).unwrap();
                done_tx.send(Some(completion.clone())).unwrap();
                assert!(woke.0.load(Ordering::Relaxed));
                assert_eq!(
                    wait.as_mut().poll(&mut Context::from_waker(&waker)),
                    Poll::Ready(Ok(completion))
                );
            }
            assert_eq!(messages, ["collecting"]);
        })
        .await
        .unwrap();
    }

    // Run this one test in the subprocess to provide controlled output on
    // every platform. The parent test suite does not wait here.
    #[test]
    fn parser_panic_backend() {
        println!("\nfixture backend PID: {}", std::process::id());
        if std::env::var_os("SECONDO_TEST_PARSER_BACKEND_SLEEP").is_some() {
            std::thread::sleep(Duration::from_secs(30));
        }
    }

    // The backend of the test below: lines, then an exit at once.
    #[test]
    fn slow_parser_backend() {
        for n in 0..SLOW_LINES {
            println!("slow line {n}");
        }
    }

    const SLOW_LINES: usize = 12;

    /// Output that is there to read when the backend exits is all read,
    /// even when parsing it takes longer than `DRAIN_GRACE`: the time
    /// bound is on waiting for output, not on handling it (#590).
    #[tokio::test]
    async fn output_there_at_the_exit_is_read_however_slow_the_parser() {
        struct SlowParser(usize);

        impl OutputParser for SlowParser {
            fn line(&mut self, line: &str) -> Option<String> {
                if line.starts_with("slow line ") {
                    self.0 += 1;
                    std::thread::sleep(Duration::from_millis(300));
                }
                None
            }

            fn session(&self) -> Option<SessionInfo> {
                None
            }

            fn finish(self: Box<Self>, _: &Exit) -> Parsed {
                Parsed {
                    result: Some(serde_json::json!({ "lines": self.0 })),
                    ..Parsed::default()
                }
            }
        }

        // The parser alone takes longer than the time bound.
        assert!(Duration::from_millis(300) * SLOW_LINES as u32 > DRAIN_GRACE);
        let dir = tempfile::tempdir().unwrap();
        let sup = Supervisor::open(SupervisorConfig::new(dir.path().join("state"))).unwrap();
        let job = sup
            .start(JobRequest {
                id: None,
                kind: "ask".to_string(),
                backend: "fixture".to_string(),
                workspace: dir.path().to_path_buf(),
                resolved: Resolved::default(),
                spec: ProcessSpec {
                    program: std::env::current_exe().unwrap(),
                    args: [
                        "--exact",
                        "supervisor::state_dir_tests::slow_parser_backend",
                        "--nocapture",
                    ]
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
                    env: Vec::new(),
                    cwd: dir.path().to_path_buf(),
                    stdin: None,
                },
                timeout: Duration::from_secs(60),
                parser: Box::new(SlowParser(0)),
                on_finish: None,
                host_session: None,
                after_run: None,
            })
            .unwrap();
        let envelope = sup
            .wait(&job.id, Duration::from_secs(30), |_| {})
            .await
            .unwrap();
        assert_eq!(
            envelope.result,
            Some(serde_json::json!({ "lines": SLOW_LINES })),
            "{envelope:?}"
        );
        assert!(
            !envelope
                .warnings
                .iter()
                .any(|w| w.contains("held its output open")),
            "{envelope:?}"
        );
    }

    #[tokio::test]
    async fn a_panicked_parser_releases_the_job_slot() {
        use std::cell::Cell;
        use std::sync::mpsc;
        use tokio::sync::oneshot;

        struct FixtureParser {
            panic_at: &'static str,
            pid: Option<u32>,
            reached: Cell<Option<oneshot::Sender<u32>>>,
        }

        impl FixtureParser {
            fn check(&self, phase: &str) {
                if self.panic_at == phase
                    && let Some(pid) = self.pid
                {
                    self.reached.take().unwrap().send(pid).unwrap();
                    panic!("fixture parser panic in {phase}");
                }
            }
        }

        impl OutputParser for FixtureParser {
            fn line(&mut self, line: &str) -> Option<String> {
                if let Some(pid) = line.strip_prefix("fixture backend PID: ") {
                    self.pid = Some(pid.parse().unwrap());
                    self.check("line");
                    return Some("fixture backend started".to_string());
                }
                None
            }

            fn session(&self) -> Option<SessionInfo> {
                self.check("session");
                self.pid.map(|_| SessionInfo {
                    provider_id: "fixture-session".to_string(),
                    resume: "fixture resume".to_string(),
                })
            }

            fn finish(self: Box<Self>, exit: &Exit) -> Parsed {
                self.check("finish");
                assert_eq!(exit.code, Some(0), "{exit:?}");
                Parsed::default()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut config = SupervisorConfig::new(dir.path().join("state"));
        config.max_jobs = 1;
        let sup = Supervisor::open(config).unwrap();
        let request = |panic_at, reached, hold| JobRequest {
            id: None,
            kind: "delegate".to_string(),
            backend: "fixture".to_string(),
            workspace: dir.path().to_path_buf(),
            resolved: Resolved::default(),
            spec: ProcessSpec {
                program: std::env::current_exe().unwrap(),
                args: [
                    "--exact",
                    "supervisor::state_dir_tests::parser_panic_backend",
                    "--nocapture",
                ]
                .into_iter()
                .map(str::to_string)
                .collect(),
                env: if hold {
                    vec![(
                        "SECONDO_TEST_PARSER_BACKEND_SLEEP".to_string(),
                        "1".to_string(),
                    )]
                } else {
                    Vec::new()
                },
                cwd: dir.path().to_path_buf(),
                stdin: None,
            },
            timeout: Duration::from_secs(20),
            parser: Box::new(FixtureParser {
                panic_at,
                pid: None,
                reached: Cell::new(reached),
            }),
            on_finish: None,
            host_session: None,
            after_run: None,
        };

        for phase in ["finish", "line", "session"] {
            let (reached, panic_reached) = oneshot::channel();
            let (events, received) = mpsc::channel();
            let collected = events.clone();
            let mut req = request(phase, Some(reached), phase != "finish");
            req.after_run = Some(Box::new(move |envelope| {
                assert_eq!(envelope.job.as_ref().unwrap().state, JobState::Failed);
                collected.send("collect").unwrap();
            }));
            req.on_finish = Some(Box::new(move || events.send("cleanup").unwrap()));
            let first = sup.start(req).expect("the previous job must free its slot");
            let pid = tokio::time::timeout(Duration::from_secs(10), panic_reached)
                .await
                .unwrap()
                .unwrap();
            let failure = sup
                .wait(&first.id, Duration::from_secs(10), |_| {})
                .await
                .unwrap();
            let job = failure.job.as_ref().unwrap();
            assert_eq!(job.state, JobState::Failed, "{phase}: {failure:?}");
            assert_eq!(job.id, first.id);
            assert!(!failure.ok);
            if phase == "finish" {
                assert_eq!(job.session.as_ref().unwrap().provider_id, "fixture-session");
            }
            let error = failure.error.as_ref().unwrap();
            assert_eq!(error.code, ErrorCode::Internal);
            assert!(error.message.contains("output parser"), "{error:?}");
            let stage = if phase == "finish" {
                "finishing"
            } else {
                "reading stdout"
            };
            assert!(error.message.contains(stage), "{error:?}");
            assert!(
                error
                    .message
                    .contains(&format!("secondo://jobs/{}/log", first.id)),
                "{error:?}"
            );

            let record = sup.record(&first.id).unwrap();
            assert_eq!(record.info.state, JobState::Failed);
            assert_eq!(record.envelope.as_ref(), Some(&failure));
            assert!(record.pid.is_none());
            #[cfg(unix)]
            assert!(
                !crate::alive(pid),
                "backend {pid} survived a panic in {phase}"
            );
            #[cfg(not(unix))]
            let _ = pid;
            assert!(!sup.lock_running().contains_key(&first.id));
            assert_eq!(
                received.try_iter().collect::<Vec<_>>(),
                ["collect", "cleanup"]
            );
            assert_eq!(
                sup.wait(&first.id, Duration::ZERO, |_| {}).await.unwrap(),
                failure
            );
            let job_dir = sup.jobs_dir.join(&first.id);
            let saved: Envelope =
                serde_json::from_slice(&std::fs::read(job_dir.join("result.json")).unwrap())
                    .unwrap();
            assert_eq!(saved, failure);
            let log = std::fs::read_to_string(job_dir.join("log.jsonl")).unwrap();
            assert!(log.contains("fixture backend PID: "), "{log}");
        }

        let (reached, panic_reached) = oneshot::channel();
        let running = sup.start(request("finish", Some(reached), true)).unwrap();
        // Wait until the parser has seen the child before issuing a cancel.
        tokio::time::timeout(Duration::from_secs(10), async {
            while sup.progress(&running.id).is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let cancelled = tokio::time::timeout(Duration::from_secs(10), sup.cancel(&running.id))
            .await
            .unwrap()
            .unwrap();
        panic_reached.await.unwrap();
        assert_eq!(cancelled.job.as_ref().unwrap().state, JobState::Cancelled);
        assert_eq!(
            cancelled.error.as_ref().unwrap().code,
            ErrorCode::JobCancelled
        );
        assert!(
            cancelled
                .warnings
                .iter()
                .any(|warning| warning.contains("output parser"))
        );

        let next = sup
            .start(request("", None, false))
            .expect("the last panic must free its slot");
        assert!(
            sup.wait(&next.id, Duration::from_secs(10), |_| {})
                .await
                .unwrap()
                .ok
        );
    }

    #[tokio::test]
    async fn a_panicked_collector_releases_the_job_slot() {
        struct FixtureParser;

        impl OutputParser for FixtureParser {
            fn line(&mut self, _: &str) -> Option<String> {
                None
            }

            fn session(&self) -> Option<SessionInfo> {
                None
            }

            fn finish(self: Box<Self>, exit: &Exit) -> Parsed {
                assert_eq!(exit.code, Some(0), "{exit:?}");
                Parsed {
                    model: Some("fixture-model".to_string()),
                    ..Parsed::default()
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut config = SupervisorConfig::new(dir.path().join("state"));
        config.max_jobs = 1;
        let sup = Supervisor::open(config).unwrap();
        let request = || JobRequest {
            id: None,
            kind: "delegate".to_string(),
            backend: "fixture".to_string(),
            workspace: dir.path().to_path_buf(),
            resolved: Resolved::default(),
            spec: ProcessSpec {
                // Run one harmless test as the backend process on every platform.
                program: std::env::current_exe().unwrap(),
                args: vec![
                    "--exact".to_string(),
                    "supervisor::state_dir_tests::the_default_idle_limit_is_ten_minutes"
                        .to_string(),
                ],
                env: Vec::new(),
                cwd: dir.path().to_path_buf(),
                stdin: None,
            },
            timeout: Duration::from_secs(15),
            parser: Box::new(FixtureParser),
            on_finish: None,
            host_session: None,
            after_run: None,
        };

        let mut first = request();
        first.after_run = Some(Box::new(|_| panic!("fixture collector panic")));
        let first = sup.start(first).unwrap();
        let failure = sup
            .wait(&first.id, Duration::from_secs(15), |_| {})
            .await
            .unwrap();
        assert!(!failure.ok, "{failure:?}");
        let job = failure
            .job
            .as_ref()
            .expect("collector failure must identify the job");
        assert_eq!(job.id, first.id);
        assert_eq!(job.state, JobState::Failed);
        assert_eq!(job.resolved.model.as_deref(), Some("fixture-model"));
        let error = failure.error.as_ref().unwrap();
        assert_eq!(error.code, ErrorCode::Internal);
        assert!(
            error.message.contains("fixture collector panic"),
            "{error:?}"
        );
        let record = sup.record(&first.id).unwrap();
        assert_eq!(record.info.state, JobState::Failed);
        assert_eq!(record.envelope.as_ref(), Some(&failure));
        assert!(!sup.lock_running().contains_key(&first.id));
        assert_eq!(
            sup.wait(&first.id, Duration::ZERO, |_| {}).await.unwrap(),
            failure
        );

        let next = sup
            .start(request())
            .expect("the failed collector must free its slot");
        assert!(
            sup.wait(&next.id, Duration::from_secs(15), |_| {})
                .await
                .unwrap()
                .ok
        );
    }

    /// The default idle limit outlasts a Codex review that reasons for
    /// several minutes without printing (#356).
    #[test]
    fn the_default_idle_limit_is_ten_minutes() {
        let config = SupervisorConfig::new(PathBuf::from("/state"));
        assert_eq!(config.idle_timeout, Duration::from_secs(600));
    }

    /// Removal on finish runs only for the claim's holder, and no one can
    /// claim a worktree while its lock is held, as cleanup holds it while
    /// collecting (#318).
    #[test]
    fn removal_needs_the_claim_and_a_held_lock_keeps_claimants_out() {
        let dir = tempfile::tempdir().unwrap();
        let sup = Supervisor::open(SupervisorConfig::new(dir.path().join("state"))).unwrap();
        let wt = dir.path().join("state/worktrees/j-a");
        std::fs::create_dir_all(&wt).unwrap();
        sup.claim_worktree(&wt, "j-new").unwrap();
        let removed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let r = removed.clone();
        Supervisor::remove_claimed(&wt, "j-old", move || {
            r.store(true, std::sync::atomic::Ordering::SeqCst)
        });
        assert!(
            !removed.load(std::sync::atomic::Ordering::SeqCst)
                && Supervisor::holds_claim(&wt, "j-new")
        );
        let r = removed.clone();
        Supervisor::remove_claimed(&wt, "j-new", move || {
            r.store(true, std::sync::atomic::Ordering::SeqCst)
        });
        assert!(removed.load(std::sync::atomic::Ordering::SeqCst) && !claim_file(&wt).exists());
        let held = lock_claim(&wt).unwrap();
        assert_eq!(sup.claim_worktree(&wt, "j-next"), Err("in use".to_string()));
        drop(held);
        let claimed = sup.claim_worktree(&wt, "j-next");
        assert!(claimed.is_ok(), "{claimed:?}");
    }

    /// Release and refresh act only on the caller's own claim (#318).
    #[test]
    fn release_and_refresh_leave_another_jobs_claim_alone() {
        let dir = tempfile::tempdir().unwrap();
        let sup = Supervisor::open(SupervisorConfig::new(dir.path().join("state"))).unwrap();
        let wt = dir.path().join("state/worktrees/j-a");
        std::fs::create_dir_all(&wt).unwrap();
        sup.claim_worktree(&wt, "j-new").unwrap();
        // A late or second release by the job it took over from.
        Supervisor::release_worktree(&wt, "j-old");
        assert!(Supervisor::holds_claim(&wt, "j-new"));
        assert!(!Supervisor::refresh_claim(&wt, "j-old"));
        assert!(Supervisor::refresh_claim(&wt, "j-new"));
        Supervisor::release_worktree(&wt, "j-new");
        assert!(!claim_file(&wt).exists());
    }

    /// Many claimants taking over one stale claim at once: exactly one
    /// wins, and its claim still names the job that worked there (#318).
    #[test]
    fn one_claimant_takes_over_a_stale_claim() {
        let dir = tempfile::tempdir().unwrap();
        let sup = std::sync::Arc::new(
            Supervisor::open(SupervisorConfig::new(dir.path().join("state"))).unwrap(),
        );
        let wt = dir.path().join("state/worktrees/j-old");
        std::fs::create_dir_all(&wt).unwrap();
        // An unrecorded claim past its grace period is stale.
        std::fs::write(claim_file(&wt), "j-old").unwrap();
        let old = std::time::SystemTime::now() - UNRECORDED_CLAIM_GRACE * 2;
        std::fs::File::options()
            .append(true)
            .open(claim_file(&wt))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let (sup, wt, barrier) = (sup.clone(), wt.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    sup.claim_worktree(&wt, &format!("j-new{i}")).is_ok()
                })
            })
            .collect();
        let won = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|ok| *ok)
            .count();
        assert_eq!(won, 1);
        let text = std::fs::read_to_string(claim_file(&wt)).unwrap();
        assert!(text.starts_with("j-new"), "{text}");
    }

    #[test]
    fn job_ids_are_checked_and_long_ones_cut() {
        assert!(check_job_id("j-1a2b3c4d").is_ok());
        for bad in ["", "..", "a/b", "j 1"] {
            assert!(check_job_id(bad).is_err(), "{bad:?}");
        }
        let long = "a".repeat(5000);
        let err = check_job_id(&long).unwrap_err();
        assert!(err.message.len() < 100, "{}", err.message);
        assert!(
            err.message.ends_with("... is not a job ID"),
            "{}",
            err.message
        );
    }

    #[test]
    fn state_dir_env_must_be_absolute() {
        let abs = std::env::temp_dir().join("secondo-state");
        assert_eq!(state_dir_from(Some(abs.clone().into()), None), Ok(abs));
        let err = state_dir_from(Some("relstate".into()), Some(PathBuf::from("/x"))).unwrap_err();
        assert!(err.contains("must be an absolute path"), "{err}");
        let platform = std::env::temp_dir();
        assert_eq!(
            state_dir_from(None, Some(platform.clone())),
            Ok(platform.join("secondo"))
        );
        assert!(
            state_dir_from(None, None)
                .unwrap_err()
                .contains("set SECONDO_STATE_DIR")
        );
    }
}
