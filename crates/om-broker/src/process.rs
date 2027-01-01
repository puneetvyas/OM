//! Stopping helper programs.

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

/// Kills an entire Unix process group (`SIGKILL`) so grandchild processes cannot hold stdout/stderr pipes open.
#[cfg(unix)]
pub(crate) fn kill_process_group(child_pid: u32) {
    if child_pid > 0 && child_pid <= i32::MAX as u32 {
        // Negative PID targets the entire process group created via `process_group(0)`.
        // SAFETY: `kill` takes two integers and touches no memory of ours. The PID is positive
        // and fits in `i32`, so negating it cannot overflow or address every process (`-1`)
        // unless the child were PID 1, which a spawned child never is.
        unsafe {
            let _ = kill(-(child_pid as i32), 9);
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn kill_process_group(_child_pid: u32) {}
