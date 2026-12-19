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

/// No start times elsewhere; Windows trees die with their Job Object.
#[cfg(not(unix))]
pub fn start_time(_pid: u32) -> Option<String> {
    None
}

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

    #[test]
    fn parent_pid_is_not_this_process() {
        let p = super::parent_pid().expect("parent pid");
        assert_ne!(p, std::process::id());
        assert!(p > 0);
    }
}
