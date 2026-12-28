//! The host process: the parent of a server or hook process.

/// This process's parent PID. The host (Claude Code, Codex) starts both its
/// MCP servers and its hooks as direct children, so a hook finds its servers
/// by this value.
#[cfg(unix)]
pub fn parent_pid() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

/// This process's parent PID, from a ToolHelp snapshot.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn parent_pid() -> Option<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    let me = std::process::id();
    // SAFETY: the snapshot handle is checked and closed; the entry is a
    // plain struct with its size set as the API requires.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        let mut ok = Process32FirstW(snap, &mut entry) != 0;
        while ok {
            if entry.th32ProcessID == me {
                found = Some(entry.th32ParentProcessID);
                break;
            }
            ok = Process32NextW(snap, &mut entry) != 0;
        }
        CloseHandle(snap);
        found
    }
}

/// Whether a process with this PID exists. Errs toward `true` where it
/// cannot tell, so nothing is treated as dead by mistake.
#[cfg(unix)]
pub fn alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None) {
        Ok(()) => true,
        Err(nix::errno::Errno::ESRCH) => false,
        Err(_) => true,
    }
}

/// Whether a process with this PID exists.
#[cfg(not(unix))]
pub fn alive(_pid: u32) -> bool {
    true
}

/// Whether a process with this PID can still run: [`alive`], and on Unix
/// not an exited child waiting to be reaped (state `Z` in
/// `/proc/<pid>/stat` on Linux, and in `ps -o stat=` on other Unix
/// systems, which costs a process). Where nothing reaps orphans, as under
/// some container inits or a host that does not wait for its children, an
/// exited process stays a zombie that signal 0 still finds. For checks
/// that a process was stopped.
pub fn running(pid: u32) -> bool {
    if !alive(pid) {
        return false;
    }
    #[cfg(target_os = "linux")]
    if let Ok(stat) = std::fs::read(format!("/proc/{pid}/stat")) {
        // The fields follow the command name, which is in parentheses and
        // may hold spaces, parentheses or bytes that are not UTF-8. A
        // zombie main thread with other threads left is still working, so
        // only a zombie with one thread counts as stopped.
        if let Some(i) = stat.iter().rposition(|&b| b == b')') {
            let rest = String::from_utf8_lossy(&stat[i + 1..]);
            let fields: Vec<&str> = rest.split_whitespace().collect();
            // Field 3 is the state and field 20 the thread count.
            return !(fields.first() == Some(&"Z") && fields.get(17) == Some(&"1"));
        }
    }
    // A `ps` that cannot run or names no state leaves the answer of
    // `alive`.
    #[cfg(all(unix, not(target_os = "linux")))]
    if let Ok(out) = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
    {
        return !String::from_utf8_lossy(&out.stdout)
            .trim_start()
            .starts_with('Z');
    }
    true
}

/// A process's start time as the OS reports it, to tell a process from a
/// later one that reused its PID. Only compared for equality.
#[cfg(target_os = "linux")]
pub fn start_time(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Field 22, counted after the command name, which may hold spaces.
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19).map(str::to_string)
}

/// A process's start time as the OS reports it.
#[cfg(all(unix, not(target_os = "linux")))]
pub fn start_time(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let text = text.trim();
    (out.status.success() && !text.is_empty()).then(|| text.to_string())
}

/// A process's start time as the OS reports it, from `GetProcessTimes`.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn start_time(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: the handle is checked and closed; the FILETIMEs are plain
    // out parameters.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        let mut code = 0u32;
        let ok = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) != 0
            && GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        // A process that exited but still has open handles is not alive.
        (ok && code == STILL_ACTIVE).then(|| {
            ((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
                .to_string()
        })
    }
}

/// No start times elsewhere.
#[cfg(not(any(unix, windows)))]
pub fn start_time(_pid: u32) -> Option<String> {
    None
}

/// A host's start time where reading it costs no extra process: Linux and
/// Windows. On macOS it would mean running `ps`, too slow for a hook.
pub fn quick_start_time(pid: u32) -> Option<String> {
    if cfg!(any(target_os = "linux", windows)) {
        start_time(pid)
    } else {
        None
    }
}

/// The PIDs above this process, nearest first, at most 64. Empty when the
/// platform does not say.
pub fn ancestors() -> Vec<u32> {
    walk(std::process::id(), parent_map(), started_after)
}

/// Follow `parents` up from `me`. The walk stops at PID 0, at a PID seen
/// before or at `me` itself, and at a parent that `newer` says started after
/// its child: on Windows the recorded parent PID is not tied to the
/// parent's lifetime, so after the parent exits its PID can belong to an
/// unrelated, later process.
fn walk(
    me: u32,
    parents: impl Fn(u32) -> Option<u32>,
    newer: impl Fn(u32, u32) -> bool,
) -> Vec<u32> {
    let mut out = Vec::new();
    let mut pid = me;
    while out.len() < 64 {
        match parents(pid) {
            Some(p) if p != 0 && p != pid && p != me && !out.contains(&p) && !newer(p, pid) => {
                out.push(p);
                pid = p;
            }
            _ => break,
        }
    }
    out
}

/// Whether `parent` started after `child`, so it cannot be its parent.
/// False when either start time is unknown. Creation times are wall-clock,
/// so a parent must be more than a second newer, which a small clock step
/// back does not reach.
#[cfg(windows)]
fn started_after(parent: u32, child: u32) -> bool {
    // FILETIME counts 100 ns intervals.
    const SLACK: u64 = 10_000_000;
    let time = |pid| start_time(pid).and_then(|t| t.parse::<u64>().ok());
    matches!((time(parent), time(child)), (Some(p), Some(c)) if p > c.saturating_add(SLACK))
}

/// Elsewhere a parent PID is the live parent (Unix reparents orphans).
#[cfg(not(windows))]
fn started_after(_parent: u32, _child: u32) -> bool {
    false
}

/// A lookup from PID to parent PID.
#[cfg(target_os = "linux")]
fn parent_map() -> impl Fn(u32) -> Option<u32> {
    |pid| {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Field 4, counted after the command name, which may hold spaces.
        let rest = &stat[stat.rfind(')')? + 1..];
        rest.split_whitespace().nth(1)?.parse().ok()
    }
}

/// A lookup from PID to parent PID, from one `ps` run.
#[cfg(all(unix, not(target_os = "linux")))]
fn parent_map() -> impl Fn(u32) -> Option<u32> {
    let table: std::collections::HashMap<u32, u32> = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid="])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
        .collect();
    move |pid| table.get(&pid).copied()
}

/// A lookup from PID to parent PID, from one ToolHelp snapshot.
#[cfg(windows)]
#[allow(unsafe_code)]
fn parent_map() -> impl Fn(u32) -> Option<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    let mut table = std::collections::HashMap::new();
    // SAFETY: as in `parent_pid`.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap != INVALID_HANDLE_VALUE {
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut ok = Process32FirstW(snap, &mut entry) != 0;
            while ok {
                table.insert(entry.th32ProcessID, entry.th32ParentProcessID);
                ok = Process32NextW(snap, &mut entry) != 0;
            }
            CloseHandle(snap);
        }
    }
    move |pid| table.get(&pid).copied()
}

/// No process table elsewhere.
#[cfg(not(any(unix, windows)))]
fn parent_map() -> impl Fn(u32) -> Option<u32> {
    |_| None
}

/// Stop the process group led by an orphaned backend `pid`. SIGKILL at
/// once would let a backend die before it stops the commands it started in
/// their own process groups (#344). The backend's guard may already be
/// stopping it, and a second SIGTERM could cut that short, so this first
/// waits out the guard's 5 s, then sends SIGTERM to a group still there,
/// and SIGKILL 5 s after that. The waits run in a detached shell, so they
/// outlive this process. Like the guard, it signals by number: a group ID
/// reused within those seconds would be signalled too.
#[cfg(unix)]
pub fn stop_group(pid: u32) {
    use std::os::unix::process::CommandExt;
    // As the guard's script in process.rs, after its wait for EOF.
    const STOP_SCRIPT: &str = "trap '' INT HUP TERM; i=0; \
        while [ $i -lt 11 ]; do kill -0 \"-$1\" 2>/dev/null || exit 0; sleep 0.5; i=$((i+1)); done; \
        kill -TERM \"-$1\" 2>/dev/null || exit 0; i=0; \
        while [ $i -lt 10 ]; do kill -0 \"-$1\" 2>/dev/null || exit 0; sleep 0.5; i=$((i+1)); done; \
        kill -KILL \"-$1\" 2>/dev/null";
    let spawned = std::process::Command::new("/bin/sh")
        .args(["-c", STOP_SCRIPT, "secondo-stop", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn();
    match spawned {
        // Reaped here while this process lives; init reaps it after.
        // A thread that cannot be made leaves it to init.
        Ok(mut child) => {
            let _ = std::thread::Builder::new().spawn(move || child.wait());
        }
        Err(_) => kill_group(pid),
    }
}

/// Nothing to do elsewhere.
#[cfg(not(unix))]
pub fn stop_group(_pid: u32) {}

/// Kill the process group led by `pid`.
#[cfg(unix)]
pub fn kill_group(pid: u32) {
    if let Ok(raw) = i32::try_from(pid) {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(raw),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
}

/// Nothing to do elsewhere.
#[cfg(not(unix))]
pub fn kill_group(_pid: u32) {}

/// No parent PID on other platforms.
#[cfg(not(any(unix, windows)))]
pub fn parent_pid() -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    /// A group is asked to stop with SIGTERM, so it can clean up, and is
    /// killed only if it ignores that (#344).
    #[cfg(unix)]
    #[test]
    fn stop_group_terms_and_then_kills_a_group_that_ignores_it() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        // Bounded: a group still there after `secs` is killed and reaped.
        fn wait(child: &mut std::process::Child, secs: u64) -> Option<std::process::ExitStatus> {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
            while std::time::Instant::now() < end {
                if let Some(status) = child.try_wait().unwrap() {
                    return Some(status);
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            super::kill_group(child.id());
            let _ = child.wait();
            None
        }
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("termed");
        let mut polite = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "trap 'touch \"$0\"; exit 0' TERM; while :; do sleep 0.1; done",
                marker.to_str().unwrap(),
            ])
            .process_group(0)
            .spawn()
            .unwrap();
        let mut stubborn = std::process::Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; while :; do sleep 0.1; done"])
            .process_group(0)
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        super::stop_group(polite.id());
        super::stop_group(stubborn.id());
        // Not before the guard's 5 s.
        std::thread::sleep(std::time::Duration::from_secs(4));
        assert!(
            polite.try_wait().unwrap().is_none(),
            "signalled during the guard's wait"
        );
        assert!(wait(&mut polite, 5).is_some(), "the group was not stopped");
        assert!(marker.exists(), "the group did not get SIGTERM");
        let status = wait(&mut stubborn, 10);
        assert_eq!(status.and_then(|s| s.signal()), Some(9), "{status:?}");
    }

    /// An exited child that is not reaped yet is a zombie: alive to signal
    /// 0, but not running (#303).
    #[cfg(unix)]
    #[test]
    fn a_zombie_is_alive_but_not_running() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        for _ in 0..100 {
            if !super::running(pid) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(super::alive(pid), "not reaped yet");
        assert!(!super::running(pid));
        child.wait().unwrap();
        assert!(super::running(std::process::id()));
    }

    #[cfg(unix)]
    #[test]
    fn start_time_is_stable_and_alive_works() {
        let me = std::process::id();
        assert!(super::alive(me));
        let a = super::start_time(me).expect("start time");
        assert_eq!(super::start_time(me), Some(a));
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let pid = child.id();
        assert!(super::start_time(pid).is_some());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!super::alive(pid));
        assert_eq!(super::start_time(pid), None);
    }

    #[cfg(windows)]
    #[test]
    fn start_time_is_stable_on_windows() {
        let me = std::process::id();
        let a = super::start_time(me).expect("start time");
        assert_eq!(super::start_time(me), Some(a));
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping -n 6 127.0.0.1 >NUL"])
            .spawn()
            .unwrap();
        let pid = child.id();
        assert!(super::start_time(pid).is_some());
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(super::start_time(pid), None);
    }

    #[test]
    fn the_walk_stops_at_a_reused_pid() {
        let table = std::collections::HashMap::from([(10, 20), (20, 30), (30, 10), (40, 50)]);
        let parents = |pid| table.get(&pid).copied();
        // A cycle back to this process stops before it.
        assert_eq!(super::walk(10, parents, |_, _| false), vec![20, 30]);
        // A parent that started after its child is not followed.
        assert_eq!(super::walk(10, parents, |p, _| p == 30), vec![20]);
        assert_eq!(super::walk(40, parents, |_, _| false), vec![50]);
    }

    #[test]
    fn ancestors_start_with_the_parent() {
        let up = super::ancestors();
        assert_eq!(up.first().copied(), super::parent_pid(), "{up:?}");
        assert!(!up.contains(&std::process::id()));
    }

    #[test]
    fn parent_pid_is_not_this_process() {
        let p = super::parent_pid().expect("parent pid");
        assert_ne!(p, std::process::id());
        assert!(p > 0);
    }
}
