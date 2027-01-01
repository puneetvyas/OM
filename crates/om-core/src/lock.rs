//! Exclusive process lock preventing two `om-core` daemons from running on one ledger (`P0-3`).
//!
//! Uses POSIX/BSD `flock(LOCK_EX | LOCK_NB)` on a `0600` lockfile held open for the lifetime of
//! the daemon. Released automatically by the kernel even on `SIGKILL` or crash.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;

extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
}

/// Exclusive non-blocking OS file lock held for the lifetime of an `om-core` daemon or IPC socket.
#[derive(Debug)]
pub struct ExclusiveFileLock {
    path: PathBuf,
    _file: File,
}

impl ExclusiveFileLock {
    /// Acquires an exclusive non-blocking lock on `lock_path` (`0600` permissions).
    /// Fails immediately if another live process already holds the lock.
    pub fn acquire(lock_path: impl AsRef<Path>) -> Result<Self, String> {
        let path = lock_path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create lock directory '{}': {e}",
                    parent.display()
                )
            })?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("failed to open lockfile '{}': {e}", path.display()))?;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));

        // SAFETY: `file.as_raw_fd()` is a valid open file descriptor owned by `file`.
        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!(
                "another om-core instance already holds exclusive lock '{}' ({err})",
                path.display()
            ));
        }

        Ok(Self { path, _file: file })
    }

    /// Acquires the standard OM home directory lock (`<om_home>/.om.lock`) before opening SQLite.
    pub fn acquire_om_home(om_home: impl AsRef<Path>) -> Result<Self, String> {
        Self::acquire(om_home.as_ref().join(".om.lock"))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}
