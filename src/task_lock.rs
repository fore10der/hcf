//! Cross-process per-task ownership/workspace lock.
//!
//! The lock file lives under `$FACTORY_HOME/locks/tasks`, outside the
//! removable task workspace, so deleting/recreating a worktree cannot move
//! or replace the lock identity. Acquisition is a non-blocking `flock` poll
//! on an async loop: the kernel releases the lock automatically when the
//! holder process exits (including SIGKILL), and dropping the guard releases
//! it immediately on future cancellation.

use std::fs::{self, File, OpenOptions};
use std::time::Duration;

use crate::error::{FactoryError, Result};
use crate::paths;

/// Held while an execution or owner lifecycle action mutates a task's
/// ownership state or workspace/Git resources. Never held across executor or
/// validation execution.
pub struct TaskLock {
    file: File,
}

impl TaskLock {
    pub async fn acquire(task_id: &str) -> Result<Self> {
        let path = paths::task_lock_path(task_id)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        lock_async(&file).await?;
        Ok(Self { file })
    }
}

impl Drop for TaskLock {
    fn drop(&mut self) {
        unlock(&self.file);
    }
}

#[cfg(unix)]
async fn lock_async(file: &File) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(code) if code == libc::EINTR => continue,
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            _ => return Err(FactoryError::Io(err)),
        }
    }
}

#[cfg(unix)]
fn unlock(file: &File) {
    use std::os::unix::io::AsRawFd;
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

#[cfg(not(unix))]
async fn lock_async(_file: &File) -> Result<()> {
    Err(FactoryError::user(
        "per-task cross-process locking is unsupported on this platform",
    ))
}

#[cfg(not(unix))]
fn unlock(_file: &File) {}
