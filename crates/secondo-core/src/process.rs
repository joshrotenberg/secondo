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

        Ok(Tree {
            child,
            pid,
            #[cfg(windows)]
            job,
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
