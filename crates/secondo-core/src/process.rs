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
    /// A backend killed after the grace period has not stopped the commands
    /// it runs in their own process groups, so those are killed too (#430).
    pub(crate) async fn kill(&mut self, grace: Duration) {
        #[cfg(unix)]
        {
            self.signal_group(nix::sys::signal::Signal::SIGTERM);
            if tokio::time::timeout(grace, self.child.wait())
                .await
                .is_err()
            {
                // Read before the kill: after it, they have another parent.
                let groups = match self.pid {
                    Some(pid) => descendant_groups(pid).await,
                    None => Vec::new(),
                };
                let _ = self.child.start_kill();
                for group in groups {
                    let _ = nix::sys::signal::killpg(
                        nix::unistd::Pid::from_raw(group),
                        nix::sys::signal::Signal::SIGKILL,
                    );
                }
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

/// The process groups, other than its own, of everything `pid` started.
/// Empty when the process table cannot be read in time.
#[cfg(unix)]
async fn descendant_groups(pid: u32) -> Vec<i32> {
    let Ok(pid) = i32::try_from(pid) else {
        return Vec::new();
    };
    match tokio::time::timeout(Duration::from_secs(2), process_table()).await {
        Ok(table) => groups_below(pid, nix::unistd::getpgrp().as_raw(), &table),
        Err(_) => Vec::new(),
    }
}

/// The groups of `pid`'s descendants in a table of PID, parent PID and
/// process group. `pid` leads its own group, which is left out, as is
/// `own`, this server's.
#[cfg(unix)]
fn groups_below(pid: i32, own: i32, table: &[(i32, i32, i32)]) -> Vec<i32> {
    let mut tree = vec![pid];
    let mut groups = Vec::new();
    let mut next = 0;
    while let Some(&parent) = tree.get(next) {
        next += 1;
        for &(child, _, group) in table.iter().filter(|(_, p, _)| *p == parent) {
            if tree.contains(&child) {
                continue;
            }
            tree.push(child);
            if group > 1 && group != pid && group != own && !groups.contains(&group) {
                groups.push(group);
            }
        }
    }
    groups
}

/// Every process's PID, parent PID and process group.
#[cfg(target_os = "linux")]
async fn process_table() -> Vec<(i32, i32, i32)> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            // A command name need not be UTF-8.
            let stat = std::fs::read(entry.path().join("stat")).ok()?;
            let stat = String::from_utf8_lossy(&stat);
            // Fields 4 and 5, counted after the command name, which may
            // hold spaces.
            let mut rest = stat[stat.rfind(')')? + 1..].split_whitespace().skip(1);
            Some((pid, rest.next()?.parse().ok()?, rest.next()?.parse().ok()?))
        })
        .collect()
}

/// Every process's PID, parent PID and process group, from one `ps` run,
/// which is killed if the caller stops waiting.
#[cfg(all(unix, not(target_os = "linux")))]
async fn process_table() -> Vec<(i32, i32, i32)> {
    let Ok(out) = tokio::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(str::parse);
            Some((
                fields.next()?.ok()?,
                fields.next()?.ok()?,
                fields.next()?.ok()?,
            ))
        })
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Run `script` with `/bin/bash` in `dir` and wait for it to write the
    /// PID of a command it started, in its own process group, to `pid`.
    async fn start(dir: &std::path::Path, script: &str) -> (Tree, i32) {
        let tree = Tree::spawn(&ProcessSpec {
            program: "/bin/bash".into(),
            args: vec!["-c".into(), script.into()],
            env: Vec::new(),
            cwd: dir.into(),
            stdin: None,
        })
        .unwrap();
        for _ in 0..1000 {
            if let Ok(text) = std::fs::read_to_string(dir.join("pid"))
                && text.ends_with('\n')
            {
                return (tree, text.trim().parse().unwrap());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the command did not start");
    }

    async fn gone(pid: i32) -> bool {
        for _ in 0..200 {
            if !crate::running(pid.try_into().unwrap()) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// A backend that ignores SIGTERM never stops its command, which is in
    /// a process group of its own (#430).
    #[tokio::test]
    async fn a_backend_killed_after_the_grace_period_leaves_no_command() {
        let dir = tempfile::tempdir().unwrap();
        let script = "trap '' TERM; set -m; sleep 300 & echo $! > pid; while :; do sleep 0.1; done";
        let (mut tree, command) = start(dir.path(), script).await;
        let group = nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(command))).unwrap();
        assert_eq!(group.as_raw(), command, "the command leads its own group");
        tree.kill(Duration::from_millis(200)).await;
        assert!(gone(command).await, "command {command} was left running");
    }

    #[test]
    fn only_groups_of_descendants_are_listed() {
        // PID, parent, group. 10 is the backend; 20 is another process.
        let table = [
            (10, 1, 10),
            (11, 10, 10),
            (12, 11, 12),
            (13, 12, 12),
            (14, 13, 14),
            (20, 1, 20),
            (21, 20, 21),
            // Moved into the server's group.
            (15, 10, 5),
        ];
        assert_eq!(groups_below(10, 5, &table), vec![12, 14]);
        assert!(groups_below(99, 5, &table).is_empty());
    }
}
