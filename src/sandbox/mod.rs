//! Platform-specific executor sandbox implementations.
//!
//! Shared permission interpretation and protected-path discovery live here;
//! macOS Seatbelt and Linux Bubblewrap + seccomp live in their own modules.
//! The implementation is selected at compile time; there is no runtime
//! configuration or backend selection.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::config::PermissionSection;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "macos")]
pub use macos::{prepare, prepare_read_only, sandbox_profile, unavailable_message};
#[cfg(target_os = "linux")]
pub use linux::{prepare, prepare_read_only, unavailable_message};

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod unsupported {
    use super::*;

    use crate::error::{FactoryError, Result};

    pub fn unavailable_message() -> String {
        "restricted execution requires a supported OS sandbox (macOS Seatbelt or Linux Bubblewrap + seccomp)".to_string()
    }

    pub fn prepare(
        _permissions: &PermissionSection,
        _worktree: &Path,
        _command: &str,
        _skip_probe: bool,
    ) -> Result<SandboxLaunch> {
        Err(FactoryError::SandboxUnavailable {
            message: unavailable_message(),
        })
    }

    pub fn prepare_read_only(
        _permissions: &PermissionSection,
        _worktree: &Path,
        _scratch: &Path,
        _command: &str,
        _skip_probe: bool,
    ) -> Result<SandboxLaunch> {
        Err(FactoryError::SandboxUnavailable {
            message: unavailable_message(),
        })
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub use unsupported::{prepare, prepare_read_only, unavailable_message};

/// Permission decisions derived once from the shared effective configuration.
///
/// `git_read` and `git_commit` keep their existing semantics on both
/// platforms: read-only Git operations are allowed and the executor can never
/// modify Git metadata or history, regardless of `git_commit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxPolicy {
    pub file_write: bool,
    pub network: bool,
    pub subprocess: bool,
}

impl SandboxPolicy {
    pub fn from_permissions(permissions: &PermissionSection) -> Self {
        Self {
            file_write: permissions.is_allowed("file_write"),
            network: permissions.is_allowed("network"),
            subprocess: permissions.is_allowed("subprocess"),
        }
    }
}

/// Platform-neutral sandbox launch description.
///
/// The owning executor applies the returned command, spawns it, and calls
/// [`SandboxLaunch::close_inherited_fds`] right after a successful spawn.
/// The launch value must stay alive for the duration of the child process:
/// Linux keeps unlinked temporary resources alive until drop.
pub struct SandboxLaunch {
    program: PathBuf,
    args: Vec<OsString>,
    seccomp_fd: Option<i32>,
    cleanup: Vec<PathBuf>,
}

impl SandboxLaunch {
    pub(crate) fn new(program: impl Into<PathBuf>, args: Vec<OsString>) -> Self {
        Self {
            program: program.into(),
            args,
            seccomp_fd: None,
            cleanup: Vec::new(),
        }
    }

    pub(crate) fn push_arg(&mut self, arg: impl Into<OsString>) {
        self.args.push(arg.into());
    }

    pub(crate) fn set_seccomp_fd(&mut self, fd: i32) {
        self.seccomp_fd = Some(fd);
    }

    pub(crate) fn add_cleanup(&mut self, path: PathBuf) {
        self.cleanup.push(path);
    }

    /// Build the process command with the platform sandbox wrapper applied.
    pub fn command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.program);
        cmd.args(&self.args);
        cmd
    }

    /// Close descriptors in the parent that only the sandboxed child needs.
    pub fn close_inherited_fds(&mut self) {
        if let Some(fd) = self.seccomp_fd.take() {
            #[cfg(unix)]
            unsafe {
                libc::close(fd);
            }
            #[cfg(not(unix))]
            let _ = fd;
        }
    }
}

impl Drop for SandboxLaunch {
    fn drop(&mut self) {
        self.close_inherited_fds();
        for path in &self.cleanup {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// Whether sandboxing is enabled by the shared `FACTORY_SANDBOX` switch.
pub fn sandbox_env_enabled() -> bool {
    std::env::var("FACTORY_SANDBOX")
        .map(|v| v != "0")
        .unwrap_or(true)
}

/// Filesystem locations holding Git metadata for a worktree.
///
/// Includes both the raw worktree paths and canonicalized paths so symlinks
/// cannot bypass the protection. Also resolves the linked worktree's
/// worktree-specific Git directory and shared repository Git directory.
pub fn git_metadata_paths(worktree: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let git_entry = worktree.join(".git");
    paths.push(git_entry.clone());
    if let Ok(canonical) = git_entry.canonicalize() {
        paths.push(canonical);
    }

    let git_dir = if git_entry.is_file() {
        std::fs::read_to_string(&git_entry)
            .ok()
            .and_then(|text| {
                text.trim()
                    .strip_prefix("gitdir:")
                    .map(|rest| rest.trim().to_string())
            })
            .map(|raw| {
                let path = PathBuf::from(raw);
                if path.is_absolute() {
                    path
                } else {
                    worktree.join(path)
                }
            })
    } else if git_entry.is_dir() {
        Some(git_entry)
    } else {
        None
    };

    if let Some(git_dir) = git_dir {
        paths.push(git_dir.clone());
        if let Ok(canonical) = git_dir.canonicalize() {
            paths.push(canonical);
        }
        if let Ok(commondir) = std::fs::read_to_string(git_dir.join("commondir")) {
            let raw = commondir.trim();
            if !raw.is_empty() {
                let common = PathBuf::from(raw);
                let common = if common.is_absolute() {
                    common
                } else {
                    git_dir.join(common)
                };
                paths.push(common.clone());
                if let Ok(canonical) = common.canonicalize() {
                    paths.push(canonical);
                }
            }
        }
    }

    paths.sort();
    paths.dedup();
    paths
}

/// Resolve the primary repository root for a linked Git worktree.
pub fn main_repo_root(worktree: &Path) -> Option<PathBuf> {
    let git_entry = worktree.join(".git");
    if !git_entry.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&git_entry).ok()?;
    let raw = text.trim().strip_prefix("gitdir:")?.trim();
    let git_dir = PathBuf::from(raw);
    let git_dir = if git_dir.is_absolute() {
        git_dir
    } else {
        worktree.join(git_dir)
    };
    let common = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|raw| {
            let p = PathBuf::from(raw.trim());
            if p.is_absolute() {
                p
            } else {
                git_dir.join(p)
            }
        })
        .unwrap_or(git_dir);
    let common = common.canonicalize().unwrap_or(common);
    if common.file_name() == Some(std::ffi::OsStr::new(".git")) {
        common.parent().map(Path::to_path_buf)
    } else {
        None
    }
}

/// Factory configuration directories that executors may read but never
/// modify: the worktree copy and the primary repository copy.
pub fn factory_config_dirs(worktree: &Path) -> Vec<PathBuf> {
    let mut raw = vec![worktree.join(".factory")];
    if let Some(repo) = main_repo_root(worktree) {
        raw.push(repo.join(".factory"));
    }
    let mut out = Vec::new();
    for dir in raw {
        if !out.contains(&dir) {
            out.push(dir.clone());
        }
        if let Ok(canonical) = dir.canonicalize() {
            if !out.contains(&canonical) {
                out.push(canonical);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// All paths whose writes are denied regardless of `file_write`: Git
/// metadata (worktree indirection, worktree-specific and shared Git
/// directories) and `.factory` configuration in the worktree or primary
/// repository.
pub fn protected_write_paths(worktree: &Path) -> Vec<PathBuf> {
    let mut paths = git_metadata_paths(worktree);
    paths.extend(factory_config_dirs(worktree));
    paths.sort();
    paths.dedup();
    paths
}

/// Credential paths whose reads are always denied, using the current HOME.
pub fn denied_read_paths() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(dirs::home_dir);
    match home {
        Some(home) => denied_read_paths_for_home(&home),
        None => Vec::new(),
    }
}

/// Credential paths whose reads are always denied for a given home
/// directory, including canonical targets for symlinked homes/entries.
pub fn denied_read_paths_for_home(home: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for cred in [".ssh", ".aws", ".gnupg", ".netrc"] {
        let path = home.join(cred);
        if !paths.contains(&path) {
            paths.push(path.clone());
        }
        if let Ok(canonical) = path.canonicalize() {
            if !paths.contains(&canonical) {
                paths.push(canonical);
            }
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_paths_cover_linked_worktree_and_indirection() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "a@b"]);
        git(&repo, &["config", "user.name", "a"]);
        std::fs::write(repo.join("f"), "hi\n").unwrap();
        git(&repo, &["add", "f"]);
        git(&repo, &["commit", "-qm", "init"]);
        git(&repo, &["branch", "feat"]);
        let wt = tmp.path().join("wt");
        git(&repo, &["worktree", "add", "-q", wt.to_str().unwrap(), "feat"]);
        std::fs::create_dir_all(repo.join(".factory")).unwrap();

        let paths = protected_write_paths(&wt);
        let canonical_repo = repo.canonicalize().unwrap();
        assert!(paths.contains(&wt.join(".git")));
        assert!(paths.contains(&wt.join(".factory")));
        assert!(paths.contains(&canonical_repo.join(".factory")));
        assert!(paths.contains(&canonical_repo.join(".git")));
        let gitdir_text = std::fs::read_to_string(wt.join(".git")).unwrap();
        let gitdir = PathBuf::from(gitdir_text.trim().strip_prefix("gitdir:").unwrap().trim());
        assert!(paths.iter().any(|p| p.ends_with(gitdir.file_name().unwrap())));
        for raw in git_metadata_paths(&wt) {
            assert!(paths.contains(&raw));
        }
    }

    #[test]
    fn protected_paths_resolve_relative_gitdir_and_shared_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let gitdir = repo.join(".git/worktrees/wt");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(repo.join(".factory")).unwrap();
        std::fs::write(repo.join(".factory/config.toml"), "").unwrap();
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();

        let paths = protected_write_paths(&wt);
        let canonical_repo = repo.canonicalize().unwrap();
        let canonical_gitdir = gitdir.canonicalize().unwrap();
        let canonical_shared = repo.join(".git").canonicalize().unwrap();
        assert!(paths.contains(&wt.join(".git")));
        assert!(paths.contains(&wt.join(".factory")));
        assert!(paths.contains(&canonical_repo.join(".factory")));
        assert!(paths.contains(&canonical_gitdir), "{paths:?}");
        assert!(paths.contains(&canonical_shared), "{paths:?}");
        assert_eq!(main_repo_root(&wt), Some(canonical_repo));
    }

    #[test]
    fn denied_read_paths_include_canonical_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".netrc"), "machine x\n").unwrap();
        let paths = denied_read_paths_for_home(&home);
        assert!(paths.contains(&home.join(".ssh")));
        assert!(paths.contains(&home.join(".aws")));
        assert!(paths.contains(&home.join(".gnupg")));
        assert!(paths.contains(&home.join(".netrc")));

        let real_ssh = tmp.path().join("real-ssh");
        std::fs::create_dir_all(&real_ssh).unwrap();
        std::fs::remove_dir_all(home.join(".ssh")).unwrap();
        std::os::unix::fs::symlink(&real_ssh, home.join(".ssh")).unwrap();
        let linked = denied_read_paths_for_home(&home);
        assert!(linked.contains(&home.join(".ssh")));
        assert!(
            linked.contains(&real_ssh.canonicalize().unwrap()),
            "canonical symlink target missing: {linked:?}"
        );
    }

    #[test]
    fn policy_derives_effective_permissions_and_denies_absence() {
        let permissions = PermissionSection {
            allow: vec!["file_write".into(), "network".into()],
        };
        let policy = SandboxPolicy::from_permissions(&permissions);
        assert!(policy.file_write);
        assert!(policy.network);
        assert!(!policy.subprocess);

        let denied = SandboxPolicy::from_permissions(&PermissionSection {
            allow: Vec::new(),
        });
        assert_eq!(
            denied,
            SandboxPolicy {
                file_write: false,
                network: false,
                subprocess: false,
            }
        );
    }
}
