//! A live witness for a process group, independent of the executor's lifetime.
//! POSIX record locks belong to a process, survive exec, and disappear on exit
//! (including SIGKILL). A copied or stale sidecar cannot reproduce the lock.
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

fn record_lock() -> libc::flock {
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    lock
}

pub(crate) struct ExecutorGroup {
    pgid: i32,
    witness: Child,
    pid_path: PathBuf,
    meta_path: PathBuf,
    metadata: File,
}

impl ExecutorGroup {
    /// Call while the original group leader is still an unreaped child.
    pub(crate) fn publish(pgid: i32, pid_path: PathBuf, meta_path: PathBuf) -> io::Result<Self> {
        // Always use a new inode, including when recovering from a crash.
        for path in [&pid_path, &meta_path] {
            if let Err(e) = fs::remove_file(path) {
                if e.kind() != io::ErrorKind::NotFound {
                    return Err(e);
                }
            }
        }
        let metadata = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&meta_path)?;
        let fd = metadata.as_raw_fd();
        let lock = record_lock();
        // This worker-owned helper receives no project environment, secrets
        // or input. It blocks on a private pipe until the worker closes it.
        let mut cmd = Command::new("/bin/cat");
        cmd.env_clear()
            .process_group(pgid)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(move || {
                if libc::signal(libc::SIGTERM, libc::SIG_IGN) == libc::SIG_ERR
                    || libc::fcntl(fd, libc::F_SETFD, 0) < 0
                    || libc::fcntl(fd, libc::F_SETLK, &lock) < 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let witness = cmd.spawn().inspect_err(|_| {
            let _ = fs::remove_file(&meta_path);
        })?;
        let mut group = Self {
            pgid,
            witness,
            pid_path,
            meta_path,
            metadata,
        };
        let owner = group.witness.id();
        writeln!(group.metadata, "group {pgid} witness {owner}")?;
        let temp = group.pid_path.with_extension(format!("pid.{owner}.tmp"));
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        write!(file, "{pgid}")
            .and_then(|_| fs::rename(&temp, &group.pid_path))
            .inspect_err(|_| {
                let _ = fs::remove_file(&temp);
            })?;
        Ok(group)
    }

    pub(crate) fn terminate(&self) {
        // The worker owns this unreaped child directly. Check its membership
        // even if the executor has exited while the streams were draining.
        unsafe {
            if libc::getpgid(self.witness.id() as i32) == self.pgid {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
        }
    }
}

impl Drop for ExecutorGroup {
    fn drop(&mut self) {
        self.terminate();
        let _ = self.witness.wait();
        if same_file(&self.metadata, &self.meta_path) {
            let _ = fs::remove_file(&self.pid_path);
            let _ = fs::remove_file(&self.meta_path);
        }
    }
}

pub(crate) fn same_file(file: &File, path: &Path) -> bool {
    matches!((file.metadata(), fs::symlink_metadata(path)),
        (Ok(a), Ok(b)) if a.is_file() && a.dev() == b.dev() && a.ino() == b.ino())
}

pub(crate) fn verified(pid: i32, path: &Path) -> Option<File> {
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    (&mut file).take(64).read_to_string(&mut text).ok()?;
    let mut lock = record_lock();
    let owned = unsafe {
        libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) == 0
            && lock.l_type == libc::F_WRLCK as libc::c_short
            && lock.l_pid > 1
            && text == format!("group {pid} witness {}\n", lock.l_pid)
            && libc::getpgid(lock.l_pid) == pid
    };
    owned.then_some(file)
}
