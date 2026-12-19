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

/// No parent PID on other platforms.
#[cfg(not(any(unix, windows)))]
pub fn parent_pid() -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn parent_pid_is_not_this_process() {
        let p = super::parent_pid().expect("parent pid");
        assert_ne!(p, std::process::id());
        assert!(p > 0);
    }
}
