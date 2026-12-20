//! Spawning a backend process as a tree that can be killed as a whole.
//!
//! On Unix the process leads its own process group, and the group is
//! signalled. On Windows it is assigned to a Job Object that kills every
//! process in it when the handle closes.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

/// What to run. No shell is involved: `program` is a resolved path and
/// `args` are passed as given.
#[derive(Debug, Clone)]
pub struct ProcessSpec {
    /// The executable.
    pub program: PathBuf,
    /// Its arguments.
    pub args: Vec<String>,
    /// Extra environment variables. `SECONDO_DEPTH=1` is always added.
    pub env: Vec<(String, String)>,
    /// Working directory.
    pub cwd: PathBuf,
    /// Written to stdin, which is then closed. `None` closes stdin at once.
    pub stdin: Option<String>,
}

/// A running process tree.
pub(crate) struct Tree {
    pub(crate) child: tokio::process::Child,
    pid: Option<u32>,
    #[cfg(windows)]
    job: Option<win32job::Job>,
    /// Stops the group if this server dies without stopping it (#327).
    #[cfg(unix)]
    _guard: Option<tokio::process::Child>,
}

/// Run by `/bin/sh` beside each backend, in its own process group, with
/// the backend's group ID as `$1`. Its stdin is a pipe whose write end only
/// this server holds: when the server exits, even by SIGKILL, the read
/// ends and the group is stopped, as a server exit does. When the job ends
/// normally the server kills the guard first, before the pipe closes.
///
/// No `--` before the group: dash refuses it. SIGKILL goes only to a group
/// still there after the grace period, checked every half second, which
/// narrows the chance of its ID being reused meanwhile.
#[cfg(unix)]
const GUARD_SCRIPT: &str = "trap '' INT HUP TERM; while read -r _; do :; done; \
    kill -TERM \"-$1\" 2>/dev/null || exit 0; i=0; \
    while [ $i -lt 10 ]; do kill -0 \"-$1\" 2>/dev/null || exit 0; sleep 0.5; i=$((i+1)); done; \
    kill -KILL \"-$1\" 2>/dev/null";

/// Start the guard for the group led by `pid`. Best effort: without one,
/// the next server's orphan sweep stops the group.
#[cfg(unix)]
fn spawn_guard(pid: u32) -> Option<tokio::process::Child> {
    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .args(["-c", GUARD_SCRIPT, "secondo-guard", &pid.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        // SIGKILL before the pipe's write end closes, so the guard never
        // sees EOF from a normal end.
        .kill_on_drop(true);
    command.spawn().ok()
}

impl Tree {
    pub(crate) fn spawn(spec: &ProcessSpec) -> std::io::Result<Tree> {
        let mut command = tokio::process::Command::new(&spec.program);
        command
            .args(&spec.args)
            .envs(spec.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .env("SECONDO_DEPTH", "1")
            .current_dir(&spec.cwd)
            .stdin(if spec.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        // The backend works in the job's directory, not in a repository an
        // inherited GIT_DIR names.
        for name in crate::git::SCRUBBED_GIT_ENV {
            if !spec.env.iter().any(|(k, _)| k == name) {
                command.env_remove(name);
            }
        }

        let child = command.spawn()?;
        let pid = child.id();

        #[cfg(windows)]
        let job = {
            // A process the child starts before assignment escapes the job.
            // Closing that gap needs a suspended start, which needs unsafe
            // code; the window is the few instructions after spawn.
            let mut info = win32job::ExtendedLimitInfo::new();
            info.limit_kill_on_job_close();
            match (
                win32job::Job::create_with_limit_info(&info),
                child.raw_handle(),
            ) {
                (Ok(job), Some(handle)) => match job.assign_process(handle as isize) {
                    Ok(()) => Some(job),
                    Err(_) => None,
                },
                _ => None,
            }
        };

        #[cfg(unix)]
        let _guard = pid.and_then(spawn_guard);

        Ok(Tree {
            child,
            pid,
            #[cfg(windows)]
            job,
            #[cfg(unix)]
            _guard,
        })
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Stop the whole tree: a polite signal, a grace period, then a kill.
    pub(crate) async fn kill(&mut self, grace: Duration) {
        #[cfg(unix)]
        {
            self.signal_group(nix::sys::signal::Signal::SIGTERM);
            if tokio::time::timeout(grace, self.child.wait())
                .await
                .is_err()
            {
                let _ = self.child.start_kill();
            }
            self.signal_group(nix::sys::signal::Signal::SIGKILL);
            let _ = self.child.wait().await;
        }
        #[cfg(windows)]
        {
            let _ = grace;
            // Dropping the job closes its handle, which kills every process
            // in it.
            self.job.take();
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = grace;
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
    }

    /// After the main process exits, kill anything it left in its group.
    pub(crate) fn reap(&mut self) {
        #[cfg(unix)]
        self.signal_group(nix::sys::signal::Signal::SIGKILL);
        #[cfg(windows)]
        {
            self.job.take();
        }
    }

    #[cfg(unix)]
    fn signal_group(&self, signal: nix::sys::signal::Signal) {
        if let Some(pid) = self.pid
            && let Ok(pid) = i32::try_from(pid)
        {
            let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid), signal);
        }
    }
}
