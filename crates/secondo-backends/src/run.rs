//! Short, bounded runs of a backend CLI for probing.
//!
//! No shell is involved: the program is resolved to a path first and the
//! arguments are passed as a vector. Stdin is closed so a CLI that waits for
//! input fails instead of hanging. The child runs in its own process group
//! on Unix, and the whole group is killed if the timeout passes, so a CLI
//! wrapper script cannot leave its children running.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// How long one probe command may take.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// What a finished command printed.
#[derive(Debug, Clone)]
pub(crate) struct Output {
    pub(crate) success: bool,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

impl Output {
    /// The first non-empty line of stderr, else of stdout.
    pub(crate) fn first_line(&self) -> Option<String> {
        first_non_empty_line(&self.stderr).or_else(|| first_non_empty_line(&self.stdout))
    }
}

pub(crate) fn first_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// Run `program args...` with a timeout. The error is a short message for
/// the probe's `problems` list.
pub(crate) async fn run(
    program: &Path,
    args: &[&str],
    envs: &[(&str, OsString)],
    timeout: Duration,
) -> Result<Output, String> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .env("SECONDO_DEPTH", "1")
        .envs(envs.iter().map(|(k, v)| (*k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|e| format!("could not start `{}`: {e}", display(program, args)))?;
    // Kills the group on every way out: timeout, a dropped call, shutdown.
    let group = GroupGuard(child.id());
    let stdout = reader(child.stdout.take());
    let stderr = reader(child.stderr.take());
    // Finish when the process exits, not when its output closes: a CLI can
    // leave a background child holding stdout.
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => return Err(format!("`{}` failed: {e}", display(program, args))),
        Err(_) => {
            return Err(format!(
                "`{}` did not finish within {} seconds",
                display(program, args),
                timeout.as_secs()
            ));
        }
    };
    // Stop what it left running, which closes the pipes, then take what
    // was read. Where the group cannot be killed (Windows), stop waiting
    // after a moment.
    drop(group);
    let drain = Duration::from_millis(500);
    let (stdout, stderr) = tokio::join!(stdout.take(drain), stderr.take(drain));
    Ok(Output {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

/// Reads a pipe in the background into a buffer that can be taken before
/// the pipe closes. Dropping it stops the reading, which closes the pipe.
struct Reader {
    buf: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

fn reader(pipe: Option<impl tokio::io::AsyncRead + Unpin + Send + 'static>) -> Reader {
    let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = buf.clone();
    let task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let Some(mut pipe) = pipe else { return };
        let mut chunk = [0u8; 8192];
        while let Ok(n) = pipe.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            if let Ok(mut b) = sink.lock() {
                b.extend_from_slice(&chunk[..n]);
            }
        }
    });
    Reader {
        buf,
        task: Some(task),
    }
}

impl Reader {
    async fn take(mut self, wait: Duration) -> Vec<u8> {
        if let Some(task) = self.task.as_mut() {
            let _ = tokio::time::timeout(wait, task).await;
        }
        // Dropping `self` aborts a task that is still reading.
        self.buf.lock().map(|b| b.clone()).unwrap_or_default()
    }
}

/// Kills a probe's process group when dropped, so whatever the probe
/// started does not outlive it (as `Tree::reap` does for jobs). On Windows
/// only the direct child is killed, by `kill_on_drop`.
struct GroupGuard(#[cfg_attr(not(unix), allow(dead_code))] Option<u32>);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.and_then(|p| i32::try_from(p).ok()) {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

fn display(program: &Path, args: &[&str]) -> String {
    let name = program
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.display().to_string());
    std::iter::once(name)
        .chain(args.iter().map(|a| (*a).to_string()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Where a backend executable comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Located {
    Found(PathBuf),
    /// The override names a path that does not exist.
    OverrideMissing(PathBuf),
    /// Not on `PATH`.
    NotFound,
}

/// Resolve a backend executable without a shell. An override path is used
/// as given and never falls back to `PATH`. `which` honours `PATHEXT` on
/// Windows.
pub(crate) fn locate(program: &str, override_path: Option<&Path>) -> Located {
    match override_path {
        Some(path) => {
            if path.is_file() {
                Located::Found(path.to_path_buf())
            } else {
                Located::OverrideMissing(path.to_path_buf())
            }
        }
        None => match which::which(OsString::from(program)) {
            Ok(path) => Located::Found(path),
            Err(_) => Located::NotFound,
        },
    }
}

/// The version number in `--version` output: the first token that starts
/// with a digit, such as `2.1.353` in `2.1.353 (Claude Code)` or `0.177.4`
/// in `codex-cli 0.177.4`.
pub(crate) fn parse_version(stdout: &str) -> Option<String> {
    stdout
        .split_whitespace()
        .find(|token| token.starts_with(|c: char| c.is_ascii_digit()))
        .map(|token| {
            token
                .trim_end_matches(|c: char| !c.is_ascii_alphanumeric())
                .to_string()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn a_probe_that_leaves_a_child_holding_stdout_finishes_on_exit() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let script = format!(
            "(sleep 30; echo x) & echo $! > '{}'; echo '2.1.353 (Claude Code)'; exit 0",
            pidfile.display()
        );
        let started = std::time::Instant::now();
        let out = run(
            Path::new("/bin/sh"),
            &["-c", &script],
            &[],
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        assert!(out.success);
        assert_eq!(out.stdout.trim(), "2.1.353 (Claude Code)");
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_probe_leaves_nothing_running() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pidfile.display());
        // The caller gives up first, as a cancelled call or Ctrl-C does.
        let gave_up = tokio::time::timeout(
            Duration::from_millis(500),
            run(
                Path::new("/bin/sh"),
                &["-c", &script],
                &[],
                Duration::from_secs(30),
            ),
        )
        .await;
        assert!(gave_up.is_err());
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let alive = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
        assert!(!alive, "the probe's child is still running");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_probe_leaves_nothing_running() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pidfile.display());
        let err = run(
            Path::new("/bin/sh"),
            &["-c", &script],
            &[],
            Duration::from_millis(500),
        )
        .await
        .unwrap_err();
        assert!(err.contains("did not finish"), "{err}");
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let alive = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
        assert!(!alive, "the probe's child is still running");
    }

    #[test]
    fn parses_claude_version() {
        assert_eq!(
            parse_version("2.1.353 (Claude Code)\n").as_deref(),
            Some("2.1.353")
        );
    }

    #[test]
    fn parses_codex_version() {
        assert_eq!(
            parse_version("codex-cli 0.177.4\n").as_deref(),
            Some("0.177.4")
        );
    }

    #[test]
    fn version_absent() {
        assert_eq!(parse_version("codex-cli\n"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn override_that_does_not_exist_is_reported_not_searched() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-claude");
        assert_eq!(
            locate("claude", Some(&missing)),
            Located::OverrideMissing(missing)
        );
    }

    #[test]
    fn first_line_prefers_stderr() {
        let out = Output {
            success: false,
            stdout: "out\n".into(),
            stderr: "\n  err line \nmore".into(),
        };
        assert_eq!(out.first_line().as_deref(), Some("err line"));
    }
}
