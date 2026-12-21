//! Cross-process per-task ownership/workspace lock.
//!
//! The ownership lock file lives under `$FACTORY_HOME/locks/tasks`, outside
//! the removable task workspace, so deleting/recreating a worktree cannot
//! move or replace the lock identity. Acquisition is a non-blocking `flock`
//! poll on an async loop: the kernel releases the lock automatically when
//! the holder process exits (including SIGKILL), and dropping the guard
//! releases it immediately on future cancellation.
//!
//! A second stable file in the same directory witnesses live Git mutation
//! processes. Every authorized Git mutation passes that descriptor to its
//! process group (and descendants inherit it). The worker never holds the
//! mutation lock itself: it is held only by the running Git process tree, so
//! abrupt worker death leaves the lock held until the last mutation-capable
//! process exits. Acquiring [`TaskLock`] verifies that the mutation lock is
//! free before ownership can transfer, and every mutating Git call waits for
//! its descendants to close the inherited descriptor before returning.
//!
//! Neither lock is explicitly unlocked. Closing the parent descriptor is the
//! only operation: POSIX `flock` locks belong to the open file description,
//! so a descendant that inherited the descriptor keeps the lock alive until
//! it also closes it or exits.

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{FactoryError, Result};
use crate::paths;

/// Held while an execution or owner lifecycle action mutates a task's
/// ownership state or workspace/Git resources. Never held across executor or
/// validation execution.
pub struct TaskLock {
    // Kept open for the guard's lifetime; closing is the only unlock.
    _file: File,
    mutation_path: PathBuf,
}

/// Descriptor inherited by a Git mutation process and its descendants.
///
/// Holding this guard owns the live mutation gate. It is dropped by the
/// parent after spawning so the process tree alone determines the lifetime;
/// a fresh acquisition after waiting for the Git child proves every process
/// that inherited the descriptor has exited.
pub(crate) struct MutationLease {
    file: File,
}

impl MutationLease {
    #[cfg(unix)]
    pub(crate) fn raw_fd(&self) -> i32 {
        use std::os::unix::io::AsRawFd;
        self.file.as_raw_fd()
    }
}

impl TaskLock {
    pub async fn acquire(task_id: &str) -> Result<Self> {
        let path = paths::task_lock_path(task_id)?;
        Self::acquire_at(&path).await
    }

    async fn acquire_at(path: &Path) -> Result<Self> {
        let file = open_lock_file(path)?;
        lock_async(&file).await?;
        // A worker death can release the ownership lock while a Git process
        // or descendant is still alive. Do not let ownership transfer until
        // the mutation witness is free as well.
        let mutation_path = mutation_lock_path(path);
        let mutation_file = open_lock_file(&mutation_path)?;
        lock_async(&mutation_file).await?;
        drop(mutation_file);
        Ok(Self {
            _file: file,
            mutation_path,
        })
    }

    /// Wait until no Git mutation process tree from an earlier operation is
    /// alive, then return a lease for the next mutation's inherited fd.
    pub(crate) async fn acquire_mutation(&self) -> Result<MutationLease> {
        let file = open_lock_file(&self.mutation_path)?;
        lock_async(&file).await?;
        Ok(MutationLease { file })
    }

    #[cfg(test)]
    pub(crate) async fn acquire_at_for_test(path: &Path) -> Result<Self> {
        Self::acquire_at(path).await
    }
}

// The fields are intentionally not explicitly unlocked: closing the last
// descriptor for the open file description releases the kernel lock, while
// descendants that inherited a lock descriptor keep their own descriptions.

fn mutation_lock_path(lock_path: &Path) -> PathBuf {
    lock_path.with_extension("git.lock")
}

fn open_lock_file(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    Ok(file)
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

#[cfg(not(unix))]
async fn lock_async(_file: &File) -> Result<()> {
    Err(FactoryError::user(
        "per-task cross-process locking is unsupported on this platform",
    ))
}
